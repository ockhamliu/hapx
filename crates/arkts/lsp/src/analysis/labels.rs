//! Label declarations from the concrete syntax tree.
//!
//! A label is a symbol of its own: `outer: for (…) { break outer; }` next to a
//! top-level `function outer()` names two different things, and the reference
//! keeps their occurrence sets disjoint (probed: `references` at either label
//! token answers the label declaration and its `break`/`continue` targets,
//! while the function keeps the function declaration and its call sites).
//!
//! A label is not a lexical binding of the scope chain, so it does not belong
//! in the binder's [`crate::analysis::scope::Scope`] tree: a value use of the
//! same name in the labelled statement's scope must not see it. The labels of
//! a file are read off the CST here instead — the declaration token of every
//! `LabeledStatement`, and the target tokens of the `break`/`continue`
//! statements whose name resolves to the innermost enclosing label of that
//! name.

use crate::syntax::{GreenElement, GreenNode, SyntaxKind, TokenKind};
use crate::text::{TextPosition, TextRange};

/// One label: its declaration token and the `break`/`continue` targets that
/// resolve to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    /// The label's name.
    pub name: String,
    /// The label declaration token (the `outer` of `outer: for (…)`) — the
    /// symbol's identity for navigation.
    pub name_range: TextRange,
    /// The `break label` / `continue label` target tokens that resolve here.
    pub target_ranges: Vec<TextRange>,
}

/// The labels of one parsed file, queried by position.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LabelIndex {
    labels: Vec<Label>,
}

impl LabelIndex {
    /// Accounted bytes this index retains, for the semantic cache's budget
    /// one label record per labelled statement, the name strings
    /// and the target lists.
    pub(crate) fn accounted_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<LabelIndex>()
            + crate::analysis::query::allocation(
                self.labels.capacity() * std::mem::size_of::<Label>(),
            );
        for label in &self.labels {
            bytes += crate::analysis::query::allocation(label.name.capacity())
                + crate::analysis::query::allocation(
                    label.target_ranges.capacity() * std::mem::size_of::<TextRange>(),
                );
        }
        bytes
    }

    /// Build the index from a parsed file's CST.
    pub fn build(green: &GreenNode) -> LabelIndex {
        let mut index = LabelIndex::default();
        let mut offset = 0u32;
        let mut open = Vec::new();
        index.collect(green, &mut offset, &mut open);
        index
    }

    /// The label occurrence at `position`: a label declaration token, or one
    /// of the `break`/`continue` targets resolving to it. `None` for every
    /// other position, including a value use of the same name.
    pub fn label_at(&self, position: TextPosition) -> Option<&Label> {
        self.labels.iter().find(|label| {
            label.name_range.contains(position)
                || label
                    .target_ranges
                    .iter()
                    .any(|range| range.contains(position))
        })
    }

    /// The name of the label declared at `name_range`: the reverse lookup the
    /// occurrence scan needs to spell a label's name, since a label is
    /// neither an ItemTree declaration nor a binder symbol.
    pub fn name_at(&self, name_range: TextRange) -> Option<&str> {
        self.labels
            .iter()
            .find(|label| label.name_range == name_range)
            .map(|label| label.name.as_str())
    }

    /// Walk the tree from `root`, recording the label declarations and the
    /// `break`/`continue` targets that resolve to them.
    ///
    /// Iterative on purpose. The CST is lossless and arbitrarily deep — the
    /// Pratt parser builds `a.b.c…`, `f()()()…` and `1+1+…` chains with loops,
    /// so no parser recursion budget bounds their depth — and this walk runs
    /// over every freshly parsed file the module graph loads. The recursive
    /// form descended one frame per CST node and overflowed a 2 MiB worker
    /// stack at ~8500 chained members, aborting the process on the query that
    /// first loaded the file. See [`Walk`] for how the recursive shape is
    /// preserved.
    fn collect(&mut self, root: &GreenNode, offset: &mut u32, open: &mut Vec<usize>) {
        let mut stack = vec![Walk::Enter(root.clone())];
        while let Some(work) = stack.pop() {
            let node = match work {
                // A token records nothing: it only moves the document-order
                // cursor every recorded range is read off.
                Walk::Advance(length) => {
                    *offset += length;
                    continue;
                }
                // Post-order half of a labelled statement: its label is in
                // scope for the statement's whole subtree and no longer.
                Walk::CloseLabel => {
                    open.pop();
                    continue;
                }
                Walk::JumpToken { name, length } => {
                    if let Some(name) = name {
                        let target = TextRange::new((*offset).into(), (*offset + length).into());
                        if let Some(index) = open
                            .iter()
                            .rev()
                            .find(|index| self.labels[**index].name == name)
                        {
                            self.labels[*index].target_ranges.push(target);
                        }
                    }
                    *offset += length;
                    continue;
                }
                Walk::Enter(node) => node,
            };
            match node.kind() {
                SyntaxKind::LabeledStatement => {
                    let children = node.children();
                    let Some(GreenElement::Token(name)) = children.first() else {
                        // No name token: nothing opens a scope, and the whole
                        // statement is skipped without recording.
                        stack.push(Walk::Advance(u32::from(node.text_len())));
                        continue;
                    };
                    let start = *offset;
                    self.labels.push(Label {
                        name: name.text().to_string(),
                        name_range: TextRange::new(
                            start.into(),
                            (start + u32::from(name.text_len())).into(),
                        ),
                        target_ranges: Vec::new(),
                    });
                    open.push(self.labels.len() - 1);
                    // The scope closes after the labelled statement's subtree,
                    // not before it: pushed first so it pops last.
                    stack.push(Walk::CloseLabel);
                    for child in children.iter().rev() {
                        push_element(&mut stack, child);
                    }
                }
                SyntaxKind::BreakStatement | SyntaxKind::ContinueStatement => {
                    // A `break`/`continue` statement: the optional identifier
                    // after the keyword is a target of the innermost enclosing
                    // label with that name.
                    let children = node.children();
                    // The keyword is the jump's first *token* child, and each
                    // later identifier token is a target; both facts depend
                    // only on the children before the token, so they are
                    // decided here rather than carried as per-child state.
                    let keyword_at = children
                        .iter()
                        .position(|child| matches!(child, GreenElement::Token(_)));
                    for (index, child) in children.iter().enumerate().rev() {
                        match child {
                            GreenElement::Token(token) => {
                                let is_target = keyword_at.is_some_and(|keyword| keyword < index)
                                    && token.kind() == SyntaxKind::Token(TokenKind::Ident);
                                stack.push(Walk::JumpToken {
                                    name: is_target.then(|| token.text().to_string()),
                                    length: u32::from(token.text_len()),
                                });
                            }
                            GreenElement::Node(node) => stack.push(Walk::Enter(node)),
                        }
                    }
                }
                _ => {
                    for child in node.children().iter().rev() {
                        push_element(&mut stack, child);
                    }
                }
            }
        }
    }
}

/// One step of [`LabelIndex::collect`]'s work stack: descent ([`Walk::Enter`]),
/// the `offset` cursor ([`Walk::Advance`] for a token that records nothing),
/// and the two actions the recursive form performed *around* a subtree —
/// [`Walk::CloseLabel`], pushed before a labelled statement's children so it
/// pops after them, and [`Walk::JumpToken`], which resolves one
/// `break`/`continue` token against the label scopes open at that point.
enum Walk {
    /// Enter `node`, whose first token is the cursor's current position.
    Enter(GreenNode),
    /// Advance the cursor by `length` bytes without recording anything.
    Advance(u32),
    /// Resolve `name` — when the token is one — against the open label scopes,
    /// then advance the cursor over `length` bytes.
    JumpToken { name: Option<String>, length: u32 },
    /// Close the label scope a `LabeledStatement` opened.
    CloseLabel,
}

/// Push `element` as one unit of work: a node to enter, or a token to advance
/// the cursor over.
fn push_element(stack: &mut Vec<Walk>, element: GreenElement<'_>) {
    match element {
        GreenElement::Node(node) => stack.push(Walk::Enter(node)),
        GreenElement::Token(token) => stack.push(Walk::Advance(u32::from(token.text_len()))),
    }
}

/// The label corpus the index tests compare the two walks on, and the
/// linked-editing consistency test replays against the index.
///
/// Every label shape the production tests above exercise, the damaged ones the
/// index must stay total on, and real-shaped ArkTS bodies with labelled control
/// flow: one table, so the resolver's own tests and the feature that consumes it
/// cover the same inputs. [`the_iterative_walk_agrees_with_the_recursive_reference`]
/// in the module's test module asserts the comparison and [`CORPUS_SIZE`] pins
/// the count, so the corpus cannot quietly shrink.
#[cfg(test)]
pub(crate) const LABEL_CORPUS: &[&str] = &[
    "function outer() { return 1; }\nfunction host() {\n  outer: for (let i = 0; i < 3; i++) {\n    if (i > 1) { break outer; }\n  }\n  return outer();\n}\n",
    "function f() {\n  loop: for (let i = 0; i < 3; i++) {\n    continue loop;\n  }\n  tick: { break tick; }\n}\n",
    "function f() {\n  loop: while (true) { break other; }\n}\n",
    "function f() {\n  loop: while (true) { break; }\n}\n",
    // Nested labels: the innermost declaration of a name wins.
    "function f() {\n  a: for (;;) {\n    a: for (;;) { break a; }\n    continue a;\n  }\n}\n",
    "function f() {\n  a: { b: { break b; } break a; }\n}\n",
    "function f() {\n  outer: for (;;) {\n    inner: for (;;) { continue outer; }\n    break inner;\n  }\n}\n",
    "function f() {\n  loop: switch (1) { case 1: break loop; }\n}\n",
    "function f() {\n  loop: try { break loop; } finally { }\n}\n",
    "function f() {\n  loop: do { break loop; } while (true);\n}\n",
    "function f() {\n  l: { if (a) { break l; } }\n}\n",
    // Damaged and truncated shapes.
    "l:",
    "l: {",
    "break;",
    "continue;",
    "break l;",
    "l: break l;",
    "l: l: l: x;",
    "function f() { l: }",
    "l: function f() {}",
    "l: class C {}",
    "l: if (a) break l;",
    "l: while (a) { continue l",
    "break l\nl: x;",
    "l: { break l; } break m;",
    "l: { l: { break l; } }",
    "l: l: break l;",
    "for (;;) { break l; }",
    "l: for (;;) { l: for (;;) { break l; } }",
    "continue l;",
    "l: x",
    "l: x; l: y;",
    // Real-shaped ArkTS with labelled control flow.
    "@Entry\n@Component\nstruct Index {\n  build() {\n    search: for (const item of this.items) {\n      if (item.done) { break search; }\n      if (item.skipped) { continue search; }\n    }\n  }\n}\n",
    "function scan(grid: number[][]) {\n  rows: for (const row of grid) {\n    cols: for (const cell of row) {\n      if (cell < 0) { continue rows; }\n      if (cell > 100) { break cols; }\n    }\n  }\n}\n",
    "function f() {\n  a: while (x) {\n    b: while (y) {\n      c: while (z) { continue a; }\n      break b;\n    }\n    continue a;\n  }\n}\n",
    "class C {\n  m() {\n    l: for (;;) { break l; }\n  }\n}\n",
    "function f() { l: { } }\n",
    "namespace N { export function f() { l: for (;;) break l; } }\n",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parse;
    use std::thread;

    /// The corpus's one occurrence, alias-named as the two-walk comparison reads
    /// it. Its size is pinned so a shrinking corpus is a test failure rather
    /// than a quieter comparison.
    const CORPUS: &[&str] = super::LABEL_CORPUS;
    const CORPUS_SIZE: usize = 38;

    /// The pre-change recursive walk, kept here as the reference the explicit
    /// work stack is measured against: the same early return for a labelled
    /// statement with no name token, the same per-token jump resolution
    /// against the open-label stack, and the same scope push/pop bracket
    /// around a labelled statement's subtree. It deliberately overflows on
    /// the deep chains
    /// [`the_iterative_walk_agrees_with_the_recursive_reference_on_deep_chains`]
    /// compares — that is the resource the fix removes — so that test runs it
    /// on an explicitly large thread.
    struct Recursive<'a> {
        index: &'a mut LabelIndex,
    }

    impl Recursive<'_> {
        /// One whole index through the recursive walk.
        fn index(green: &GreenNode) -> LabelIndex {
            let mut index = LabelIndex::default();
            let mut offset = 0u32;
            let mut open = Vec::new();
            Recursive { index: &mut index }.collect(green, &mut offset, &mut open);
            index
        }

        fn collect(&mut self, node: &GreenNode, offset: &mut u32, open: &mut Vec<usize>) {
            match node.kind() {
                SyntaxKind::LabeledStatement => self.collect_label(node, offset, open),
                SyntaxKind::BreakStatement | SyntaxKind::ContinueStatement => {
                    self.collect_jump(node, offset, open);
                }
                _ => {
                    for child in node.children() {
                        self.collect_element(child, offset, open);
                    }
                }
            }
        }

        fn collect_label(&mut self, node: &GreenNode, offset: &mut u32, open: &mut Vec<usize>) {
            let Some(GreenElement::Token(name)) = node.children().first() else {
                advance(node, offset);
                return;
            };
            let start = *offset;
            self.index.labels.push(Label {
                name: name.text().to_string(),
                name_range: TextRange::new(
                    start.into(),
                    (start + u32::from(name.text_len())).into(),
                ),
                target_ranges: Vec::new(),
            });
            open.push(self.index.labels.len() - 1);
            for child in node.children() {
                self.collect_element(child, offset, open);
            }
            open.pop();
        }

        fn collect_jump(&mut self, node: &GreenNode, offset: &mut u32, open: &mut Vec<usize>) {
            let mut seen_keyword = false;
            for child in node.children() {
                match child {
                    GreenElement::Token(token) => {
                        let length = u32::from(token.text_len());
                        if !seen_keyword {
                            seen_keyword = true;
                        } else if token.kind() == SyntaxKind::Token(TokenKind::Ident) {
                            let target =
                                TextRange::new((*offset).into(), (*offset + length).into());
                            if let Some(index) = open
                                .iter()
                                .rev()
                                .find(|index| self.index.labels[**index].name == token.text())
                            {
                                self.index.labels[*index].target_ranges.push(target);
                            }
                        }
                        *offset += length;
                    }
                    GreenElement::Node(node) => self.collect(&node, offset, open),
                }
            }
        }

        fn collect_element(
            &mut self,
            element: GreenElement<'_>,
            offset: &mut u32,
            open: &mut Vec<usize>,
        ) {
            match element {
                GreenElement::Node(node) => self.collect(&node, offset, open),
                GreenElement::Token(token) => *offset += u32::from(token.text_len()),
            }
        }
    }

    /// Advance over a subtree without recording anything, as the recursive
    /// reference did before a single `Walk::Advance` replaced it.
    fn advance(node: &GreenNode, offset: &mut u32) {
        for child in node.children() {
            match child {
                GreenElement::Node(node) => advance(&node, offset),
                GreenElement::Token(token) => *offset += u32::from(token.text_len()),
            }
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

    fn label_name_at(source: &str, needle: &str, occurrence: usize) -> Option<String> {
        let index = LabelIndex::build(&parse(source).green);
        let position = TextPosition::new(offset_of(source, needle, occurrence));
        index.label_at(position).map(|label| label.name.clone())
    }

    #[test]
    fn label_declaration_and_its_jump_targets_are_label_occurrences() {
        let source = "function outer() { return 1; }\nfunction host() {\n  outer: for (let i = 0; i < 3; i++) {\n    if (i > 1) { break outer; }\n  }\n  return outer();\n}\n";
        // The label declaration and the `break` target carry the label; the
        // function declaration and the call are value occurrences.
        assert_eq!(label_name_at(source, "outer", 1).as_deref(), Some("outer"));
        assert_eq!(label_name_at(source, "outer", 2).as_deref(), Some("outer"));
        assert_eq!(label_name_at(source, "outer", 0), None);
        assert_eq!(label_name_at(source, "outer", 3), None);
    }

    #[test]
    fn targets_resolve_the_innermost_enclosing_label() {
        let source = "function f() {\n  loop: for (let i = 0; i < 3; i++) {\n    continue loop;\n  }\n  tick: { break tick; }\n}\n";
        assert_eq!(label_name_at(source, "loop", 0).as_deref(), Some("loop"));
        assert_eq!(label_name_at(source, "loop", 1).as_deref(), Some("loop"));
        assert_eq!(label_name_at(source, "tick", 0).as_deref(), Some("tick"));
        assert_eq!(label_name_at(source, "tick", 1).as_deref(), Some("tick"));

        // A `break` outside any label of that name is not a label occurrence.
        let source = "function f() {\n  loop: while (true) { break other; }\n}\n";
        assert_eq!(label_name_at(source, "loop", 0).as_deref(), Some("loop"));
        assert_eq!(label_name_at(source, "other", 0), None);

        // An unlabelled `break` names nothing.
        let source = "function f() {\n  loop: while (true) { break; }\n}\n";
        assert_eq!(label_name_at(source, "loop", 0).as_deref(), Some("loop"));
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
                LabelIndex::build(&green),
                Recursive::index(&green),
                "the two walks must agree on {source:?}"
            );
        }
    }

    #[test]
    fn the_iterative_walk_agrees_with_the_recursive_reference_on_deep_chains() {
        // This walk visits every CST node, and the chains below nest the CST
        // once per token without spending a parser budget unit, so they are
        // the shapes that reached the recursive form's stack limit. The
        // reference needs a stack proportional to the chain, so the
        // comparison runs on an explicitly large thread; the 2 MiB worker
        // stack is covered through the real query entry points in
        // `tests/syntax/deep_nesting.rs`.
        for (shape, source) in [
            ("member", format!("let x = a{};", ".b".repeat(20_000))),
            ("callchain", format!("let x = f(){};", "()".repeat(20_000))),
            ("binary", format!("let x = {}1;", "1+".repeat(20_000))),
        ] {
            let (recursive, iterative) = thread::Builder::new()
                .stack_size(128 * 1024 * 1024)
                .spawn(move || {
                    let green = parse(&source).green;
                    (Recursive::index(&green), LabelIndex::build(&green))
                })
                .expect("spawn comparison thread")
                .join()
                .expect("comparison thread must return, not abort");
            assert_eq!(recursive, iterative, "the two walks must agree on {shape}");
        }
    }
}
