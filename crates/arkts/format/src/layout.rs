//! Iterative lossless-CST walk that builds the layout document.
//!
//! Every structural decision is made by a small planning function over one
//! node's *direct* children. Child nodes are pushed back as work items, so the
//! walk itself is one `while` loop on a heap stack: a 20 000-term member chain
//! or a deeply nested array never grows the call stack, whatever the source
//! depth. Whitespace trivia is discarded (the renderer owns line endings and
//! indentation) while comments and the shebang are kept as significant items.
//!
//! # What is preserved
//!
//! Token spellings are never rewritten: string, template, regex, number,
//! identifier and directive bytes are copied from the shared CST. Template
//! expressions are emitted as one verbatim region because their interpolation
//! text is already part of the token stream. Semicolons, commas, decorators,
//! import order and the presence or absence of a final newline are never
//! invented or removed.
//!
//! # What is laid out
//!
//! The formatter owns only whitespace: two-space levels (the caller's
//! [`FormatOptions`](hapx_format::FormatOptions) actually decides the width),
//! brace placement, operator/colon spacing, the corpus-observed blank-line
//! grouping, and the document algebra's groups for calls, objects, arrays and
//! chains. Unrecognised nodes are emitted verbatim rather than guessed at.

use arkts_syntax::{GreenElement, GreenNode, GreenToken, SyntaxKind, TokenKind};
use hapx_format::Doc;

/// Builds the document for one parsed source file.
pub(crate) fn build(root: &GreenNode) -> Doc {
    let mut printer = Printer {
        stack: vec![Task::Visit(Elem::Node(root.clone()), Ctx::Normal)],
        out: Vec::new(),
        marks: Vec::new(),
    };
    printer.run()
}

/// Where the current node sits in a call chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ctx {
    Normal,
    /// A member-chain segment that must put every `.` on its own line.
    Chain {
        broken: bool,
    },
}

/// One owned child of a CST node.
#[derive(Clone)]
enum Elem {
    Node(GreenNode),
    Token(GreenToken),
}

impl Elem {
    fn kind(&self) -> SyntaxKind {
        match self {
            Self::Node(node) => node.kind(),
            Self::Token(token) => token.kind(),
        }
    }

    fn text(&self) -> Option<&str> {
        match self {
            Self::Node(_) => None,
            Self::Token(token) => Some(token.text()),
        }
    }

    fn as_node(&self) -> Option<&GreenNode> {
        match self {
            Self::Node(node) => Some(node),
            Self::Token(_) => None,
        }
    }
}

/// One direct child plus whether original trivia before it contained a line
/// break. Whitespace tokens themselves are not part of the list.
struct RawChild {
    elem: Elem,
    newline_before: bool,
}

/// A command for the iterative printer.
enum Task {
    Visit(Elem, Ctx),
    Token(GreenToken),
    Comment(GreenToken),
    Verbatim(String),
    Raw(&'static str),
    Space,
    HardLine,
    BlankLine,
    SoftLine,
    GroupStart,
    GroupEnd,
    IndentStart,
    IndentEnd,
}

#[derive(Clone, Copy)]
enum MarkKind {
    Group,
    Indent,
}

struct Mark {
    kind: MarkKind,
    index: usize,
}

struct Printer {
    stack: Vec<Task>,
    out: Vec<Doc>,
    marks: Vec<Mark>,
}

impl Printer {
    fn run(&mut self) -> Doc {
        while let Some(task) = self.stack.pop() {
            match task {
                Task::Visit(elem, ctx) => self.plan(elem, ctx),
                Task::Token(token) => self.out.push(text_doc(token.text())),
                Task::Comment(token) => self.out.push(comment_doc(token.text())),
                Task::Verbatim(text) => self.out.push(text_doc(&text)),
                Task::Raw(text) => self.out.push(Doc::text(text)),
                Task::Space => self.out.push(Doc::text(" ")),
                Task::HardLine => self.out.push(Doc::hard_line()),
                Task::BlankLine => {
                    self.out.push(Doc::hard_line());
                    self.out.push(Doc::hard_line());
                }
                Task::SoftLine => self.out.push(Doc::soft_line()),
                Task::GroupStart => self.marks.push(Mark {
                    kind: MarkKind::Group,
                    index: self.out.len(),
                }),
                Task::GroupEnd => {
                    let mark = self.pop_mark(MarkKind::Group);
                    let content = Doc::concat(self.out.split_off(mark));
                    self.out.push(content.group());
                }
                Task::IndentStart => self.marks.push(Mark {
                    kind: MarkKind::Indent,
                    index: self.out.len(),
                }),
                Task::IndentEnd => {
                    let mark = self.pop_mark(MarkKind::Indent);
                    let content = Doc::concat(self.out.split_off(mark));
                    self.out.push(content.indent());
                }
            }
        }
        assert!(
            self.marks.is_empty(),
            "every group/indent marker must be closed"
        );
        Doc::concat(std::mem::take(&mut self.out))
    }

    fn pop_mark(&mut self, expected: MarkKind) -> usize {
        let mark = self
            .marks
            .pop()
            .expect("marker must be pushed before it closes");
        assert!(
            std::mem::discriminant(&mark.kind) == std::mem::discriminant(&expected),
            "nested markers must close in order"
        );
        mark.index
    }

    fn push_all(&mut self, tasks: Vec<Task>) {
        for task in tasks.into_iter().rev() {
            self.stack.push(task);
        }
    }

    fn plan(&mut self, elem: Elem, ctx: Ctx) {
        match elem {
            Elem::Token(token) => {
                if matches!(
                    token.kind(),
                    SyntaxKind::LineComment | SyntaxKind::BlockComment | SyntaxKind::Shebang
                ) {
                    self.out.push(comment_doc(token.text()));
                } else {
                    self.out.push(text_doc(token.text()));
                }
            }
            Elem::Node(node) => self.plan_node(node, ctx),
        }
    }

    fn plan_node(&mut self, node: GreenNode, ctx: Ctx) {
        match node.kind() {
            SyntaxKind::SourceFile => self.plan_source(&node),
            SyntaxKind::BlockStatement => self.plan_block(&node),
            SyntaxKind::ObjectExpression => self.plan_object(&node),
            SyntaxKind::ObjectBindingPattern => self.plan_object(&node),
            SyntaxKind::ArrayExpression => self.plan_array(&node),
            SyntaxKind::ArrayBindingPattern => self.plan_array(&node),
            SyntaxKind::TypeLiteral => self.plan_type_literal(&node),
            SyntaxKind::CallExpression => self.plan_call(&node, ctx),
            SyntaxKind::MemberExpression => self.plan_member(&node, ctx),
            SyntaxKind::EtsComponentExpression => self.plan_ets(&node),
            SyntaxKind::FunctionDeclaration | SyntaxKind::FunctionExpression => {
                self.plan_function(&node);
            }
            SyntaxKind::ClassDeclaration | SyntaxKind::ClassExpression => {
                self.plan_braced_declaration(&node, BodyKind::Class);
            }
            SyntaxKind::StructDeclaration => {
                self.plan_braced_declaration(&node, BodyKind::Struct);
            }
            SyntaxKind::InterfaceDeclaration => self.plan_interface(&node),
            SyntaxKind::NamespaceDeclaration => self.plan_namespace(&node),
            SyntaxKind::AnnotationDeclaration => {
                self.plan_braced_declaration(&node, BodyKind::Interface);
            }
            SyntaxKind::EnumDeclaration => self.plan_enum(&node),
            SyntaxKind::TypeAliasDeclaration => self.plan_type_alias(&node),
            SyntaxKind::VariableDeclarator | SyntaxKind::AssignmentExpression => {
                self.plan_assignment(&node);
            }
            SyntaxKind::PropertyAssignment => self.plan_property(&node),
            SyntaxKind::BinaryExpression => self.plan_binary(&node),
            SyntaxKind::ConditionalExpression | SyntaxKind::ConditionalType => {
                self.plan_conditional(&node);
            }
            SyntaxKind::PrefixUnaryExpression => self.plan_prefix(&node),
            SyntaxKind::PostfixUpdateExpression => self.plan_postfix(&node),
            SyntaxKind::TypeAnnotation => self.plan_type_annotation(&node),
            SyntaxKind::ArrowFunctionExpression => self.plan_arrow(&node),
            SyntaxKind::SwitchStatement => self.plan_switch(&node),
            SyntaxKind::SwitchCase => self.plan_switch_case(&node),
            SyntaxKind::IfStatement => self.plan_if(&node),
            SyntaxKind::DoWhileStatement => self.plan_do_while(&node),
            SyntaxKind::TemplateExpression | SyntaxKind::TemplateLiteralType => {
                self.push_all(vec![Task::Verbatim(node.text())]);
            }
            SyntaxKind::TaggedTemplateExpression => {
                let elems = significant(&node);
                let mut tasks = Vec::new();
                for elem in elems {
                    tasks.push(Task::Visit(elem, Ctx::Normal));
                }
                self.push_all(tasks);
            }
            // `Error`/`ErrorExpression` never reach the printer: the public
            // entry point rejects them. Keeping a verbatim arm here means a
            // unit-level caller cannot lose bytes either.
            SyntaxKind::Error | SyntaxKind::ErrorExpression => {
                self.push_all(vec![Task::Verbatim(node.text())]);
            }
            _ => self.plan_inline(&node, ctx),
        }
    }

    fn plan_inline(&mut self, node: &GreenNode, ctx: Ctx) {
        let elems = significant(node);
        // Only a definite type-parameter/type-argument node gets generic
        // closer tracking. Expression nodes keep ordinary operator spacing.
        if matches!(
            node.kind(),
            SyntaxKind::TypeParameterList | SyntaxKind::TypeArguments | SyntaxKind::GenericType
        ) {
            self.push_all(inline_type_tasks(&elems, ctx));
        } else {
            self.push_all(inline_tasks(&elems, ctx));
        }
    }

    fn plan_source(&mut self, node: &GreenNode) {
        let raw = raw_children(node);
        let items = collect_items(&raw[..]);
        self.push_all(items_tasks(&items, BodyKind::Source));
    }

    fn plan_block(&mut self, node: &GreenNode) {
        let raw = raw_children(node);
        let Some((open, close)) = brace_bounds(&raw) else {
            self.push_all(vec![Task::Verbatim(node.text())]);
            return;
        };
        self.push_all(braced_body_tasks(&raw, open, close, BodyKind::Block));
    }

    fn plan_object(&mut self, node: &GreenNode) {
        let raw = raw_children(node);
        let Some((open, close)) = brace_bounds(&raw) else {
            self.push_all(vec![Task::Verbatim(node.text())]);
            return;
        };
        if body_has_comment(&raw, open, close) {
            self.push_all(braced_body_tasks(&raw, open, close, BodyKind::Block));
        } else {
            self.push_all(object_like_tasks(&raw, open, close, ","));
        }
    }

    fn plan_type_literal(&mut self, node: &GreenNode) {
        let raw = raw_children(node);
        let Some((open, close)) = brace_bounds(&raw) else {
            self.push_all(vec![Task::Verbatim(node.text())]);
            return;
        };
        if body_has_comment(&raw, open, close) {
            self.push_all(braced_body_tasks(&raw, open, close, BodyKind::Block));
        } else {
            self.push_all(object_like_tasks(&raw, open, close, ";"));
        }
    }

    fn plan_array(&mut self, node: &GreenNode) {
        let raw = raw_children(node);
        let Some((open, close)) = bracket_bounds(&raw) else {
            self.push_all(vec![Task::Verbatim(node.text())]);
            return;
        };
        if body_has_comment(&raw, open, close) {
            self.push_all(braced_body_tasks(&raw, open, close, BodyKind::Block));
        } else {
            self.push_all(array_tasks(&raw, open, close));
        }
    }

    fn plan_call(&mut self, node: &GreenNode, ctx: Ctx) {
        let raw = raw_children(node);
        let direct_dots = direct_dot_count(&raw);
        if direct_dots > 0 {
            let broken = match ctx {
                Ctx::Chain { broken } => broken,
                Ctx::Normal => direct_dots >= 5 || direct_dot_newline(&raw),
            };
            let mut tasks = Vec::new();
            let base_is_ets = raw
                .iter()
                .find(|child| !is_whitespace(&child.elem))
                .is_some_and(|child| child.elem.kind() == SyntaxKind::EtsComponentExpression);
            if broken && !base_is_ets {
                tasks.push(Task::IndentStart);
            }
            let mut first = true;
            for child in &raw {
                if is_whitespace(&child.elem) {
                    continue;
                }
                let is_dot = is_dot(&child.elem);
                if first {
                    tasks.push(Task::Visit(child.elem.clone(), Ctx::Normal));
                    first = false;
                } else if is_dot {
                    if broken {
                        tasks.push(Task::HardLine);
                    }
                    tasks.push(Task::Visit(child.elem.clone(), Ctx::Normal));
                } else {
                    tasks.push(Task::Visit(child.elem.clone(), Ctx::Normal));
                }
            }
            if broken && !base_is_ets {
                tasks.push(Task::IndentEnd);
            }
            self.push_all(tasks);
            return;
        }

        let broken = match ctx {
            Ctx::Chain { broken } => broken,
            Ctx::Normal => chain_needs_break(node),
        };
        let outer = matches!(ctx, Ctx::Normal);
        let mut tasks = Vec::new();
        if broken && outer {
            tasks.push(Task::IndentStart);
        }
        tasks.extend(call_tasks(&raw, broken));
        if broken && outer {
            tasks.push(Task::IndentEnd);
        }
        self.push_all(tasks);
    }

    fn plan_member(&mut self, node: &GreenNode, ctx: Ctx) {
        let raw = raw_children(node);
        let broken = matches!(ctx, Ctx::Chain { broken: true });
        let mut tasks = Vec::new();
        let mut object: Option<Elem> = None;
        let mut first = true;
        for child in &raw {
            if is_whitespace(&child.elem) {
                continue;
            }
            if first {
                object = Some(child.elem.clone());
                tasks.push(Task::Visit(child.elem.clone(), ctx));
                first = false;
            } else if is_dot(&child.elem) {
                // The first call of a chain stays on the base expression's
                // line (`o.a()`); only subsequent member calls break. An
                // object that is itself a call or member is a later segment.
                let continues = object.as_ref().is_some_and(|object| {
                    matches!(
                        object.kind(),
                        SyntaxKind::CallExpression | SyntaxKind::MemberExpression
                    )
                });
                if broken && continues {
                    tasks.push(Task::HardLine);
                }
                tasks.push(Task::Visit(child.elem.clone(), ctx));
            } else {
                tasks.push(Task::Visit(child.elem.clone(), ctx));
            }
        }
        self.push_all(tasks);
    }

    fn plan_ets(&mut self, node: &GreenNode) {
        let raw = raw_children(node);
        let elems: Vec<Elem> = raw
            .iter()
            .filter(|child| !is_whitespace(&child.elem))
            .map(|child| child.elem.clone())
            .collect();
        let body = elems
            .iter()
            .position(|elem| elem.kind() == SyntaxKind::BlockStatement);
        let mut tasks = Vec::new();
        match body {
            Some(body) => {
                tasks.extend(inline_tasks(&elems[..body], Ctx::Normal));
                tasks.push(Task::Space);
                tasks.push(Task::Visit(elems[body].clone(), Ctx::Normal));
                let tail = &elems[body + 1..];
                if tail.is_empty() {
                    self.push_all(tasks);
                    return;
                }
                let dots = tail.iter().filter(|elem| is_dot(elem)).count();
                let broken = dots >= 5 || direct_dot_newline(&raw);
                if broken {
                    let mut segment: Vec<Elem> = Vec::new();
                    for elem in tail {
                        if is_dot(elem) && !segment.is_empty() {
                            tasks.push(Task::HardLine);
                            tasks.extend(inline_tasks(&segment, Ctx::Normal));
                            segment = Vec::new();
                        }
                        segment.push(elem.clone());
                    }
                    if !segment.is_empty() {
                        tasks.push(Task::HardLine);
                        tasks.extend(inline_tasks(&segment, Ctx::Normal));
                    }
                } else {
                    tasks.extend(inline_tasks(tail, Ctx::Normal));
                }
            }
            None => tasks.extend(inline_tasks(&elems, Ctx::Normal)),
        }
        self.push_all(tasks);
    }

    fn plan_function(&mut self, node: &GreenNode) {
        let raw = raw_children(node);
        let body = declaration_brace_bounds(&raw);
        let header: Vec<Elem> = match body {
            Some((open, _)) => raw[..open]
                .iter()
                .filter(|child| !is_whitespace(&child.elem))
                .map(|child| child.elem.clone())
                .collect(),
            None => significant(node),
        };
        let (decorators, rest) = split_decorators(&header);
        let mut tasks = Vec::new();
        for decorator in &decorators {
            tasks.extend(inline_tasks(decorator, Ctx::Normal));
            tasks.push(Task::HardLine);
        }
        tasks.extend(declaration_header_tasks(&header[rest..], Ctx::Normal));
        if let Some((open, close)) = body {
            tasks.push(Task::Space);
            tasks.extend(braced_body_tasks(&raw, open, close, BodyKind::Block));
        }
        self.push_all(tasks);
    }

    fn plan_braced_declaration(&mut self, node: &GreenNode, body_kind: BodyKind) {
        let raw = raw_children(node);
        let Some((open, close)) = declaration_brace_bounds(&raw) else {
            self.push_all(vec![Task::Verbatim(node.text())]);
            return;
        };
        let header: Vec<Elem> = raw[..open]
            .iter()
            .filter(|child| !is_whitespace(&child.elem))
            .map(|child| child.elem.clone())
            .collect();
        // `@interface` is the annotation declaration's own keyword, not a
        // decorator on a following declaration. A decorator scan here used to
        // split the keyword from its name and print `@interface\nName`.
        let (decorators, rest) = if node.kind() == SyntaxKind::AnnotationDeclaration {
            (Vec::new(), 0)
        } else {
            split_decorators(&header)
        };
        let mut tasks = Vec::new();
        for decorator in &decorators {
            tasks.extend(inline_tasks(decorator, Ctx::Normal));
            tasks.push(Task::HardLine);
        }
        tasks.extend(declaration_header_tasks(&header[rest..], Ctx::Normal));
        tasks.push(Task::Space);
        // An empty annotation body prints on one line (`@interface Empty {}`);
        // a comment-only body still goes through the braced path so the
        // comment keeps its owner.
        if node.kind() == SyntaxKind::AnnotationDeclaration
            && raw[open + 1..close]
                .iter()
                .all(|child| is_whitespace(&child.elem))
        {
            tasks.push(Task::Raw("{}"));
        } else {
            tasks.extend(braced_body_tasks(&raw, open, close, body_kind));
        }
        self.push_all(tasks);
    }

    fn plan_interface(&mut self, node: &GreenNode) {
        let raw = raw_children(node);
        let Some((open, close)) = declaration_brace_bounds(&raw) else {
            self.push_all(vec![Task::Verbatim(node.text())]);
            return;
        };
        let header: Vec<Elem> = raw[..open]
            .iter()
            .filter(|child| !is_whitespace(&child.elem))
            .map(|child| child.elem.clone())
            .collect();
        let (decorators, rest) = split_decorators(&header);
        let mut tasks = Vec::new();
        for decorator in &decorators {
            tasks.extend(inline_tasks(decorator, Ctx::Normal));
            tasks.push(Task::HardLine);
        }
        tasks.extend(declaration_header_tasks(&header[rest..], Ctx::Normal));
        tasks.push(Task::Space);

        let body = &raw[open + 1..close];
        let mut items = collect_items(body);
        let member_count = items.iter().filter(|item| item.node.is_some()).count();
        let only_simple =
            items.len() == 1 && items[0].leading.is_empty() && items[0].trailing.is_empty();
        // `member_count == 0` also covers a comment-only body: only a truly
        // empty body may collapse to `{}`, or the comment would be dropped and
        // the fingerprint check would reject the candidate.
        if items.is_empty() {
            tasks.push(Task::Raw("{}"));
        } else if member_count == 1 && only_simple {
            let open_token = token_at(&raw, open).expect("brace token");
            let close_token = token_at(&raw, close).expect("brace token");
            tasks.push(Task::GroupStart);
            tasks.push(Task::Token(open_token));
            tasks.push(Task::IndentStart);
            tasks.push(Task::SoftLine);
            let item = items.remove(0);
            tasks.extend(inline_tasks(&item_elems(&item), Ctx::Normal));
            tasks.push(Task::IndentEnd);
            tasks.push(Task::SoftLine);
            tasks.push(Task::Token(close_token));
            tasks.push(Task::GroupEnd);
        } else {
            tasks.extend(braced_body_tasks(&raw, open, close, BodyKind::Interface));
        }
        self.push_all(tasks);
    }

    fn plan_namespace(&mut self, node: &GreenNode) {
        let raw = raw_children(node);
        let Some((open, close)) = declaration_brace_bounds(&raw) else {
            self.push_all(vec![Task::Verbatim(node.text())]);
            return;
        };
        let header: Vec<Elem> = raw[..open]
            .iter()
            .filter(|child| !is_whitespace(&child.elem))
            .map(|child| child.elem.clone())
            .collect();
        let mut tasks = inline_tasks(&header, Ctx::Normal);
        tasks.push(Task::Space);
        tasks.extend(braced_body_tasks(&raw, open, close, BodyKind::Source));
        self.push_all(tasks);
    }

    fn plan_enum(&mut self, node: &GreenNode) {
        let raw = raw_children(node);
        let Some((open, close)) = declaration_brace_bounds(&raw) else {
            self.push_all(vec![Task::Verbatim(node.text())]);
            return;
        };
        let header: Vec<Elem> = raw[..open]
            .iter()
            .filter(|child| !is_whitespace(&child.elem))
            .map(|child| child.elem.clone())
            .collect();
        let mut tasks = inline_tasks(&header, Ctx::Normal);
        tasks.push(Task::Space);
        if body_has_comment(&raw, open, close) {
            tasks.extend(braced_body_tasks(&raw, open, close, BodyKind::Block));
        } else {
            tasks.extend(object_like_tasks(&raw, open, close, ","));
        }
        self.push_all(tasks);
    }

    fn plan_type_alias(&mut self, node: &GreenNode) {
        let elems = significant(node);
        self.push_all(assignment_tasks(&elems));
    }

    fn plan_assignment(&mut self, node: &GreenNode) {
        let elems = significant(node);
        self.push_all(assignment_tasks(&elems));
    }

    fn plan_property(&mut self, node: &GreenNode) {
        let elems = significant(node);
        let Some(colon) = elems.iter().position(|elem| is_text(elem, ":")) else {
            self.push_all(inline_tasks(&elems, Ctx::Normal));
            return;
        };
        let mut tasks = inline_tasks(&elems[..colon], Ctx::Normal);
        tasks.push(Task::Visit(elems[colon].clone(), Ctx::Normal));
        tasks.push(Task::Space);
        tasks.extend(inline_tasks(&elems[colon + 1..], Ctx::Normal));
        self.push_all(tasks);
    }

    fn plan_binary(&mut self, node: &GreenNode) {
        let elems = significant(node);
        if elems.len() < 2 {
            self.push_all(inline_tasks(&elems, Ctx::Normal));
            return;
        }
        let mut tasks = inline_tasks(&elems[..1], Ctx::Normal);
        tasks.push(Task::Space);
        tasks.push(Task::Visit(elems[1].clone(), Ctx::Normal));
        tasks.push(Task::Space);
        tasks.extend(inline_tasks(&elems[2..], Ctx::Normal));
        self.push_all(tasks);
    }

    fn plan_conditional(&mut self, node: &GreenNode) {
        let elems = significant(node);
        let mut tasks = Vec::new();
        for (index, elem) in elems.into_iter().enumerate() {
            if index > 0 {
                tasks.push(Task::Space);
            }
            tasks.push(Task::Visit(elem, Ctx::Normal));
        }
        self.push_all(tasks);
    }

    fn plan_prefix(&mut self, node: &GreenNode) {
        let elems = significant(node);
        if elems.is_empty() {
            return;
        }
        let mut tasks = vec![Task::Visit(elems[0].clone(), Ctx::Normal)];
        let keyword = elems[0]
            .text()
            .is_some_and(|text| matches!(text, "await" | "typeof" | "void" | "delete" | "keyof"));
        if keyword {
            tasks.push(Task::Space);
        }
        tasks.extend(inline_tasks(&elems[1..], Ctx::Normal));
        self.push_all(tasks);
    }

    fn plan_postfix(&mut self, node: &GreenNode) {
        let elems = significant(node);
        self.push_all(inline_tasks(&elems, Ctx::Normal));
    }

    fn plan_type_annotation(&mut self, node: &GreenNode) {
        let elems = significant(node);
        let Some(colon) = elems.iter().position(|elem| is_text(elem, ":")) else {
            self.push_all(inline_tasks(&elems, Ctx::Normal));
            return;
        };
        let mut tasks = inline_tasks(&elems[..=colon], Ctx::Normal);
        tasks.push(Task::Space);
        tasks.extend(inline_tasks(&elems[colon + 1..], Ctx::Normal));
        self.push_all(tasks);
    }

    fn plan_arrow(&mut self, node: &GreenNode) {
        let elems = significant(node);
        if let Some(body) = elems
            .iter()
            .position(|elem| elem.kind() == SyntaxKind::BlockStatement)
        {
            let mut tasks = inline_tasks(&elems[..body], Ctx::Normal);
            tasks.push(Task::Space);
            tasks.push(Task::Visit(elems[body].clone(), Ctx::Normal));
            self.push_all(tasks);
        } else {
            self.push_all(inline_tasks(&elems, Ctx::Normal));
        }
    }

    fn plan_if(&mut self, node: &GreenNode) {
        let elems = significant(node);
        let Some(else_position) = elems.iter().position(|elem| is_text(elem, "else")) else {
            self.push_all(inline_tasks(&elems, Ctx::Normal));
            return;
        };
        let consequent_is_block = elems[..else_position]
            .last()
            .is_some_and(|elem| elem.kind() == SyntaxKind::BlockStatement);
        let mut tasks = inline_tasks(&elems[..else_position], Ctx::Normal);
        if consequent_is_block {
            tasks.push(Task::Space);
        } else {
            tasks.push(Task::HardLine);
        }
        tasks.push(Task::Visit(elems[else_position].clone(), Ctx::Normal));
        if else_position + 1 < elems.len() {
            tasks.push(Task::Space);
            tasks.extend(inline_tasks(&elems[else_position + 1..], Ctx::Normal));
        }
        self.push_all(tasks);
    }

    fn plan_do_while(&mut self, node: &GreenNode) {
        let elems = significant(node);
        let Some(while_position) = elems.iter().position(|elem| is_text(elem, "while")) else {
            self.push_all(inline_tasks(&elems, Ctx::Normal));
            return;
        };
        let body_is_block = elems[..while_position]
            .last()
            .is_some_and(|elem| elem.kind() == SyntaxKind::BlockStatement);
        let mut tasks = inline_tasks(&elems[..while_position], Ctx::Normal);
        if body_is_block {
            tasks.push(Task::Space);
        } else {
            tasks.push(Task::HardLine);
        }
        tasks.extend(inline_tasks(&elems[while_position..], Ctx::Normal));
        self.push_all(tasks);
    }

    fn plan_switch(&mut self, node: &GreenNode) {
        let raw = raw_children(node);
        let Some((open, close)) = brace_bounds(&raw) else {
            self.push_all(vec![Task::Verbatim(node.text())]);
            return;
        };
        let header: Vec<Elem> = raw[..open]
            .iter()
            .filter(|child| !is_whitespace(&child.elem))
            .map(|child| child.elem.clone())
            .collect();
        let mut tasks = inline_tasks(&header, Ctx::Normal);
        tasks.push(Task::Space);
        tasks.extend(braced_body_tasks(&raw, open, close, BodyKind::Switch));
        self.push_all(tasks);
    }

    fn plan_switch_case(&mut self, node: &GreenNode) {
        let raw = raw_children(node);
        let Some(colon) = raw.iter().position(|child| is_text(&child.elem, ":")) else {
            self.push_all(vec![Task::Verbatim(node.text())]);
            return;
        };
        let header: Vec<Elem> = raw[..=colon]
            .iter()
            .filter(|child| !is_whitespace(&child.elem))
            .map(|child| child.elem.clone())
            .collect();
        let mut tasks = inline_tasks(&header, Ctx::Normal);
        let body = &raw[colon + 1..];
        let mut items = collect_items(body);
        let open_comment = take_open_comment(&mut items);
        if let Some(comment) = open_comment {
            tasks.push(Task::Space);
            tasks.push(Task::Comment(comment));
        }
        if !items.is_empty() {
            tasks.push(Task::IndentStart);
            tasks.push(Task::HardLine);
            tasks.extend(items_tasks(&items, BodyKind::Block));
            tasks.push(Task::IndentEnd);
        }
        self.push_all(tasks);
    }
}

/// How a braced list groups its items vertically.
#[derive(Clone, Copy)]
enum BodyKind {
    Source,
    Block,
    Class,
    Struct,
    Interface,
    Switch,
}

/// One item of a braced or source-level list.
struct ListItem {
    leading: Vec<GreenToken>,
    first_leading_same_line: bool,
    prefix: Vec<GreenToken>,
    node: Option<GreenNode>,
    tokens: Vec<GreenToken>,
    trailing: Vec<GreenToken>,
}

fn comment_doc(text: &str) -> Doc {
    let Some(newline) = text.find('\n') else {
        return Doc::text(text.to_owned());
    };
    let first_end = if text[..newline].ends_with('\r') {
        newline - 1
    } else {
        newline
    };
    // The renderer applies current indentation to a text leaf's first line.
    // A block comment's continuation lines keep their original bytes, so a
    // reindented first line does not silently rewrite the comment body.
    Doc::concat([
        Doc::text(text[..first_end].to_owned()),
        Doc::verbatim(text[first_end..].to_owned()),
    ])
}

fn text_doc(text: &str) -> Doc {
    if text.contains('\n') || text.contains('\r') {
        Doc::verbatim(text.to_owned())
    } else {
        Doc::text(text.to_owned())
    }
}

fn raw_children(node: &GreenNode) -> Vec<RawChild> {
    let mut children = Vec::new();
    let mut newline = false;
    for child in node.children() {
        match child {
            GreenElement::Token(token) if token.kind() == SyntaxKind::Whitespace => {
                newline |= token.text().contains('\n') || token.text().contains('\r');
            }
            GreenElement::Token(token) => {
                children.push(RawChild {
                    elem: Elem::Token(token.clone()),
                    newline_before: newline,
                });
                newline = false;
            }
            GreenElement::Node(node) => {
                children.push(RawChild {
                    elem: Elem::Node(node),
                    newline_before: newline,
                });
                newline = false;
            }
        }
    }
    children
}

fn significant(node: &GreenNode) -> Vec<Elem> {
    raw_children(node)
        .into_iter()
        .filter(|child| !is_whitespace(&child.elem))
        .map(|child| child.elem)
        .collect()
}

fn is_whitespace(elem: &Elem) -> bool {
    elem.kind() == SyntaxKind::Whitespace
}

fn is_comment(elem: &Elem) -> bool {
    matches!(
        elem.kind(),
        SyntaxKind::LineComment | SyntaxKind::BlockComment | SyntaxKind::Shebang
    )
}

fn is_text(elem: &Elem, text: &str) -> bool {
    elem.text() == Some(text)
}

fn is_dot(elem: &Elem) -> bool {
    matches!(elem.text(), Some("." | "?."))
}

fn token_at(children: &[RawChild], index: usize) -> Option<GreenToken> {
    match &children.get(index)?.elem {
        Elem::Token(token) => Some(token.clone()),
        Elem::Node(_) => None,
    }
}

fn body_has_comment(children: &[RawChild], open: usize, close: usize) -> bool {
    children[open + 1..close]
        .iter()
        .any(|child| is_comment(&child.elem))
}

fn brace_bounds(children: &[RawChild]) -> Option<(usize, usize)> {
    let open = children
        .iter()
        .position(|child| is_text(&child.elem, "{"))?;
    let close = children
        .iter()
        .rposition(|child| is_text(&child.elem, "}"))?;
    if close <= open {
        return None;
    }
    Some((open, close))
}

/// The body-brace pair of a declaration or function: the last significant
/// child is `}` and its matching `{`, found by brace depth backwards, opens the
/// body.
///
/// `brace_bounds` above takes the first `{` in the direct-child list. That is
/// right for the expression containers it serves, whose braces are the node's
/// own, but declaration headers (class/struct/interface) are a flat token run:
/// a generic constraint `{ x: number }` or a decorator argument `{ a: 1 }`
/// put a balanced brace pair *before* the body. The first brace then stood in
/// for the body, so the real body and everything between it and the header
/// literal were emitted as header text. Matching the final closer backwards
/// skips every earlier balanced pair, whatever kind of bracket encloses it.
fn declaration_brace_bounds(children: &[RawChild]) -> Option<(usize, usize)> {
    let close = children
        .iter()
        .rposition(|child| !is_whitespace(&child.elem))?;
    if !is_text(&children[close].elem, "}") {
        return None;
    }
    let mut depth = 0usize;
    for index in (0..=close).rev() {
        if is_text(&children[index].elem, "}") {
            depth += 1;
        } else if is_text(&children[index].elem, "{") {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some((index, close));
            }
        }
    }
    None
}

fn bracket_bounds(children: &[RawChild]) -> Option<(usize, usize)> {
    let open = children
        .iter()
        .position(|child| is_text(&child.elem, "["))?;
    let close = children
        .iter()
        .rposition(|child| is_text(&child.elem, "]"))?;
    if close <= open {
        return None;
    }
    Some((open, close))
}

fn collect_items(children: &[RawChild]) -> Vec<ListItem> {
    let mut items: Vec<ListItem> = Vec::new();
    let mut pending: Vec<GreenToken> = Vec::new();
    let mut pending_same_line = false;
    let mut current: Option<usize> = None;

    for child in children {
        match &child.elem {
            Elem::Token(token) if is_comment(&child.elem) => {
                if !child.newline_before
                    && pending.is_empty()
                    && let Some(index) = current
                {
                    items[index].trailing.push(token.clone());
                    continue;
                }
                if pending.is_empty() {
                    pending_same_line = !child.newline_before;
                }
                pending.push(token.clone());
            }
            Elem::Token(token) => {
                if !pending.is_empty() {
                    items.push(ListItem {
                        leading: std::mem::take(&mut pending),
                        first_leading_same_line: pending_same_line,
                        prefix: Vec::new(),
                        node: None,
                        tokens: Vec::new(),
                        trailing: Vec::new(),
                    });
                    current = Some(items.len() - 1);
                    pending_same_line = false;
                }
                if matches!(
                    token.kind(),
                    SyntaxKind::Token(TokenKind::Comma) | SyntaxKind::Token(TokenKind::Semi)
                ) {
                    if let Some(index) = current {
                        items[index].tokens.push(token.clone());
                    } else {
                        items.push(ListItem {
                            leading: Vec::new(),
                            first_leading_same_line: false,
                            prefix: Vec::new(),
                            node: None,
                            tokens: vec![token.clone()],
                            trailing: Vec::new(),
                        });
                        current = Some(items.len() - 1);
                    }
                } else if let Some(index) = current {
                    if items[index].node.is_some() {
                        items.push(ListItem {
                            leading: Vec::new(),
                            first_leading_same_line: false,
                            prefix: Vec::new(),
                            node: None,
                            tokens: vec![token.clone()],
                            trailing: Vec::new(),
                        });
                        current = Some(items.len() - 1);
                    } else {
                        items[index].tokens.push(token.clone());
                    }
                } else {
                    items.push(ListItem {
                        leading: Vec::new(),
                        first_leading_same_line: false,
                        prefix: Vec::new(),
                        node: None,
                        tokens: vec![token.clone()],
                        trailing: Vec::new(),
                    });
                    current = Some(items.len() - 1);
                }
            }
            Elem::Node(node) => {
                if !pending.is_empty() {
                    items.push(ListItem {
                        leading: std::mem::take(&mut pending),
                        first_leading_same_line: pending_same_line,
                        prefix: Vec::new(),
                        node: None,
                        tokens: Vec::new(),
                        trailing: Vec::new(),
                    });
                    pending_same_line = false;
                }
                if let Some(index) = current {
                    let merge = items[index].node.is_none()
                        && !items[index].tokens.is_empty()
                        && items[index].tokens.iter().all(|token| {
                            matches!(token.kind(), SyntaxKind::Token(TokenKind::Ident))
                        });
                    if merge {
                        items[index].prefix = std::mem::take(&mut items[index].tokens);
                        items[index].node = Some(node.clone());
                        continue;
                    }
                }
                items.push(ListItem {
                    leading: Vec::new(),
                    first_leading_same_line: false,
                    prefix: Vec::new(),
                    node: Some(node.clone()),
                    tokens: Vec::new(),
                    trailing: Vec::new(),
                });
                current = Some(items.len() - 1);
            }
        }
    }

    if !pending.is_empty() {
        items.push(ListItem {
            leading: pending,
            first_leading_same_line: pending_same_line,
            prefix: Vec::new(),
            node: None,
            tokens: Vec::new(),
            trailing: Vec::new(),
        });
    }
    items
}

fn item_elems(item: &ListItem) -> Vec<Elem> {
    let mut elems = Vec::new();
    for token in &item.prefix {
        elems.push(Elem::Token(token.clone()));
    }
    if let Some(node) = &item.node {
        elems.push(Elem::Node(node.clone()));
    }
    for token in &item.tokens {
        elems.push(Elem::Token(token.clone()));
    }
    elems
}

fn items_tasks(items: &[ListItem], kind: BodyKind) -> Vec<Task> {
    let mut tasks = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            match separator(kind, &items[index - 1], item) {
                Separator::Line => tasks.push(Task::HardLine),
                Separator::Blank => tasks.push(Task::BlankLine),
            }
        }
        for (comment_index, comment) in item.leading.iter().enumerate() {
            tasks.push(Task::Comment(comment.clone()));
            let more = comment_index + 1 < item.leading.len()
                || item.node.is_some()
                || !item.tokens.is_empty()
                || !item.trailing.is_empty();
            if more {
                tasks.push(Task::HardLine);
            }
        }
        if !item.prefix.is_empty() {
            tasks.extend(inline_tasks(&item_elems(item), Ctx::Normal));
        } else {
            if let Some(node) = &item.node {
                tasks.push(Task::Visit(Elem::Node(node.clone()), Ctx::Normal));
            }
            for token in &item.tokens {
                tasks.push(Task::Token(token.clone()));
            }
        }
        for comment in &item.trailing {
            tasks.push(Task::Space);
            tasks.push(Task::Comment(comment.clone()));
        }
    }
    tasks
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Separator {
    Line,
    Blank,
}

fn separator(kind: BodyKind, previous: &ListItem, next: &ListItem) -> Separator {
    match kind {
        BodyKind::Block | BodyKind::Switch => Separator::Line,
        BodyKind::Class | BodyKind::Struct | BodyKind::Interface => {
            let both_fields = matches!(
                (
                    previous.node.as_ref().map(GreenNode::kind),
                    next.node.as_ref().map(GreenNode::kind)
                ),
                (
                    Some(SyntaxKind::FieldDeclaration),
                    Some(SyntaxKind::FieldDeclaration)
                )
            );
            if both_fields {
                Separator::Line
            } else if previous.node.is_some() && next.node.is_none() {
                Separator::Blank
            } else if previous.node.is_none() && next.node.is_none() {
                Separator::Line
            } else {
                Separator::Blank
            }
        }
        BodyKind::Source => {
            let previous_kind = source_item_kind(previous);
            let next_kind = source_item_kind(next);
            match (previous_kind, next_kind) {
                (Some(previous_kind), Some(next_kind))
                    if previous_kind.is_declaration() && next_kind.is_declaration() =>
                {
                    if same_group(previous_kind, next_kind) {
                        Separator::Line
                    } else {
                        Separator::Blank
                    }
                }
                (Some(previous_kind), None) if previous_kind.is_declaration() => Separator::Blank,
                _ => Separator::Line,
            }
        }
    }
}

fn source_item_kind(item: &ListItem) -> Option<SyntaxKind> {
    let kind = item.node.as_ref().map(GreenNode::kind)?;
    // `export default <expression>` reaches the CST as direct `export` /
    // `default` tokens followed by an `ExpressionStatement`, not as its own
    // node. It is a declaration for vertical spacing purposes.
    if kind == SyntaxKind::ExpressionStatement
        && item
            .prefix
            .first()
            .is_some_and(|token| token.text() == "export")
    {
        return Some(SyntaxKind::ExportDeclaration);
    }
    Some(kind)
}

fn same_group(left: SyntaxKind, right: SyntaxKind) -> bool {
    matches!(
        (left, right),
        (SyntaxKind::ImportDeclaration, SyntaxKind::ImportDeclaration)
            | (
                SyntaxKind::VariableDeclaration,
                SyntaxKind::VariableDeclaration
            )
            | (
                SyntaxKind::TypeAliasDeclaration,
                SyntaxKind::TypeAliasDeclaration
            )
            | (
                SyntaxKind::VariableDeclaration,
                SyntaxKind::TypeAliasDeclaration
            )
            | (
                SyntaxKind::TypeAliasDeclaration,
                SyntaxKind::VariableDeclaration
            )
    )
}

fn braced_body_tasks(
    children: &[RawChild],
    open: usize,
    close: usize,
    kind: BodyKind,
) -> Vec<Task> {
    let open_token = token_at(children, open).expect("open brace");
    let close_token = token_at(children, close).expect("close brace");
    let body = &children[open + 1..close];
    let mut items = collect_items(body);
    let open_comment = take_open_comment(&mut items);
    if items.is_empty() && open_comment.is_none() {
        return vec![
            Task::Token(open_token),
            Task::HardLine,
            Task::Token(close_token),
        ];
    }
    let mut tasks = vec![Task::Token(open_token), Task::IndentStart];
    if let Some(comment) = open_comment {
        tasks.push(Task::Space);
        tasks.push(Task::Comment(comment));
    }
    tasks.push(Task::HardLine);
    tasks.extend(items_tasks(&items, kind));
    tasks.push(Task::IndentEnd);
    tasks.push(Task::HardLine);
    tasks.push(Task::Token(close_token));
    tasks
}

fn take_open_comment(items: &mut [ListItem]) -> Option<GreenToken> {
    let first = items.first_mut()?;
    if first.first_leading_same_line && !first.leading.is_empty() {
        let comment = first.leading.remove(0);
        if first.leading.is_empty() {
            first.first_leading_same_line = false;
        }
        return Some(comment);
    }
    None
}

fn object_like_tasks(
    children: &[RawChild],
    open: usize,
    close: usize,
    separator: &str,
) -> Vec<Task> {
    let open_token = token_at(children, open).expect("open brace");
    let close_token = token_at(children, close).expect("close brace");
    let body: Vec<Elem> = children[open + 1..close]
        .iter()
        .filter(|child| !is_whitespace(&child.elem))
        .map(|child| child.elem.clone())
        .collect();
    if body.is_empty() {
        return vec![Task::Token(open_token), Task::Token(close_token)];
    }
    let mut tasks = vec![
        Task::GroupStart,
        Task::Token(open_token),
        Task::IndentStart,
        Task::SoftLine,
    ];
    for elem in body {
        if is_text(&elem, separator) {
            tasks.push(Task::Visit(elem, Ctx::Normal));
            tasks.push(Task::SoftLine);
        } else {
            let line_comment = elem.kind() == SyntaxKind::LineComment;
            tasks.push(Task::Visit(elem, Ctx::Normal));
            if line_comment {
                tasks.push(Task::HardLine);
            }
        }
    }
    tasks.push(Task::IndentEnd);
    tasks.push(Task::SoftLine);
    tasks.push(Task::Token(close_token));
    tasks.push(Task::GroupEnd);
    tasks
}

fn array_tasks(children: &[RawChild], open: usize, close: usize) -> Vec<Task> {
    let open_token = token_at(children, open).expect("open bracket");
    let close_token = token_at(children, close).expect("close bracket");
    let body: Vec<Elem> = children[open + 1..close]
        .iter()
        .filter(|child| !is_whitespace(&child.elem))
        .map(|child| child.elem.clone())
        .collect();
    if body.is_empty() {
        return vec![Task::Token(open_token), Task::Token(close_token)];
    }
    let mut tasks = vec![Task::Token(open_token), Task::IndentStart];
    let mut index = 0;
    while index < body.len() {
        let elem = &body[index];
        if is_text(elem, ",") {
            tasks.push(Task::Visit(elem.clone(), Ctx::Normal));
            if index + 1 < body.len() {
                tasks.push(Task::GroupStart);
                tasks.push(Task::SoftLine);
                tasks.push(Task::Visit(body[index + 1].clone(), Ctx::Normal));
                tasks.push(Task::GroupEnd);
                index += 2;
                continue;
            }
        } else {
            tasks.push(Task::Visit(elem.clone(), Ctx::Normal));
        }
        index += 1;
    }
    tasks.push(Task::IndentEnd);
    tasks.push(Task::Token(close_token));
    tasks
}

fn assignment_tasks(elems: &[Elem]) -> Vec<Task> {
    let operator = elems.iter().position(|elem| {
        elem.text().is_some_and(|text| {
            matches!(
                text,
                "=" | "+="
                    | "-="
                    | "*="
                    | "/="
                    | "%="
                    | "**="
                    | "&="
                    | "|="
                    | "^="
                    | "<<="
                    | ">>="
                    | ">>>="
                    | "&&="
                    | "||="
                    | "??="
            )
        })
    });
    let Some(operator) = operator else {
        return inline_tasks(elems, Ctx::Normal);
    };
    let mut tasks = inline_tasks(&elems[..operator], Ctx::Normal);
    tasks.push(Task::Space);
    tasks.push(Task::Visit(elems[operator].clone(), Ctx::Normal));
    if operator + 1 < elems.len() {
        if rhs_stays_attached(&elems[operator + 1]) {
            tasks.push(Task::Space);
            tasks.extend(inline_tasks(&elems[operator + 1..], Ctx::Normal));
        } else {
            tasks.push(Task::GroupStart);
            tasks.push(Task::IndentStart);
            tasks.push(Task::SoftLine);
            tasks.extend(inline_tasks(&elems[operator + 1..], Ctx::Normal));
            tasks.push(Task::IndentEnd);
            tasks.push(Task::GroupEnd);
        }
    }
    tasks
}

fn rhs_stays_attached(elem: &Elem) -> bool {
    matches!(
        elem.kind(),
        SyntaxKind::ObjectExpression
            | SyntaxKind::ObjectBindingPattern
            | SyntaxKind::TypeLiteral
            | SyntaxKind::CallExpression
            | SyntaxKind::NewExpression
            | SyntaxKind::ArrowFunctionExpression
            | SyntaxKind::FunctionExpression
            | SyntaxKind::ClassExpression
            | SyntaxKind::EtsComponentExpression
    )
}

fn call_tasks(children: &[RawChild], broken: bool) -> Vec<Task> {
    let elems: Vec<Elem> = children
        .iter()
        .filter(|child| !is_whitespace(&child.elem))
        .map(|child| child.elem.clone())
        .collect();
    let chain_ctx = Ctx::Chain { broken };
    let mut tasks = Vec::new();
    let mut index = 0;
    if let Some(first) = elems.first() {
        tasks.push(Task::Visit(first.clone(), chain_ctx));
        index = 1;
    }
    while index < elems.len() {
        if is_text(&elems[index], "(") {
            let close = elems[index + 1..]
                .iter()
                .position(|elem| is_text(elem, ")"))
                .map(|offset| index + 1 + offset);
            if let Some(close) = close {
                tasks.push(Task::Visit(elems[index].clone(), Ctx::Normal));
                tasks.extend(argument_tasks(&elems[index + 1..close]));
                tasks.push(Task::Visit(elems[close].clone(), Ctx::Normal));
                index = close + 1;
                continue;
            }
        }
        tasks.push(Task::Visit(elems[index].clone(), chain_ctx));
        index += 1;
    }
    tasks
}

fn argument_tasks(args: &[Elem]) -> Vec<Task> {
    let mut tasks = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    let mut first = true;
    while index <= args.len() {
        let at_end = index == args.len();
        if at_end || is_text(&args[index], ",") {
            let argument = &args[start..index];
            if !argument.is_empty() {
                if first {
                    tasks.extend(inline_tasks(argument, Ctx::Normal));
                    first = false;
                } else {
                    tasks.push(Task::GroupStart);
                    tasks.push(Task::IndentStart);
                    tasks.push(Task::SoftLine);
                    tasks.extend(inline_tasks(argument, Ctx::Normal));
                    tasks.push(Task::IndentEnd);
                    tasks.push(Task::GroupEnd);
                }
            }
            if !at_end {
                tasks.push(Task::Visit(args[index].clone(), Ctx::Normal));
                start = index + 1;
            }
        }
        index += 1;
    }
    tasks
}

fn direct_dot_count(children: &[RawChild]) -> usize {
    children.iter().filter(|child| is_dot(&child.elem)).count()
}

fn direct_dot_newline(children: &[RawChild]) -> bool {
    let mut newline = false;
    for child in children {
        if is_whitespace(&child.elem) {
            continue;
        }
        if is_dot(&child.elem) && child.newline_before {
            return true;
        }
        newline = child.newline_before;
    }
    newline
}

fn member_dot_newline(node: &GreenNode) -> bool {
    let mut newline = false;
    for child in node.children() {
        match child {
            GreenElement::Token(token) if token.kind() == SyntaxKind::Whitespace => {
                newline |= token.text().contains('\n') || token.text().contains('\r');
            }
            GreenElement::Token(token) => {
                if matches!(token.text(), "." | "?.") && newline {
                    return true;
                }
                newline = false;
            }
            GreenElement::Node(_) => newline = false,
        }
    }
    false
}

fn chain_needs_break(node: &GreenNode) -> bool {
    let mut count = 0usize;
    let mut newline = false;
    let mut current = node.clone();
    let mut guard = 0usize;
    loop {
        guard += 1;
        if guard > 100_000 {
            return true;
        }
        let raw = raw_children(&current);
        let dots = direct_dot_count(&raw);
        if dots > 0 {
            count += dots;
            newline |= direct_dot_newline(&raw);
            break;
        }
        let elems = significant(&current);
        let Some(first) = elems.first().and_then(Elem::as_node) else {
            break;
        };
        if first.kind() == SyntaxKind::MemberExpression {
            count += 1;
            newline |= member_dot_newline(first);
            let members = significant(first);
            let Some(object) = members.first().and_then(Elem::as_node) else {
                break;
            };
            if object.kind() == SyntaxKind::CallExpression {
                current = object.clone();
                continue;
            }
            if object.kind() == SyntaxKind::MemberExpression {
                newline |= member_dot_newline(object);
            }
            break;
        }
        if first.kind() == SyntaxKind::CallExpression {
            current = first.clone();
            continue;
        }
        break;
    }
    count >= 5 || newline
}

fn split_decorators(elems: &[Elem]) -> (Vec<Vec<Elem>>, usize) {
    let mut decorators = Vec::new();
    let mut index = 0;
    while index < elems.len() && is_text(&elems[index], "@") {
        let start = index;
        index += 1;
        if index < elems.len() {
            index += 1;
        }
        if index < elems.len() && is_text(&elems[index], "(") {
            let mut depth = 0usize;
            while index < elems.len() {
                if is_text(&elems[index], "(") {
                    depth += 1;
                } else if is_text(&elems[index], ")") {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        index += 1;
                        break;
                    }
                }
                index += 1;
            }
        }
        decorators.push(elems[start..index].to_vec());
    }
    (decorators, index)
}

fn inline_tasks(elems: &[Elem], ctx: Ctx) -> Vec<Task> {
    inline_tasks_with_generic_closers(elems, ctx, &[])
}

/// [`inline_tasks`] for a whole type-parameter/type-argument node.
///
/// The node is type syntax end to end, so every angle run in it is a generic
/// run and its closers glue left (`Array<Array<T>>`, never
/// `Array<Array<T >>`).
fn inline_type_tasks(elems: &[Elem], ctx: Ctx) -> Vec<Task> {
    let closers = type_run_generic_closers(elems);
    inline_tasks_with_generic_closers(elems, ctx, &closers)
}

/// [`inline_tasks`] for a declaration header (class/struct/interface/function/
/// annotation).
///
/// Headers are flat token runs, so an angle pair in a decorator argument or a
/// heritage expression is ordinary comparison/shift syntax. Only the runs the
/// declaration grammar makes type syntax — the type-parameter list and a
/// heritage entry's type arguments at parenthesis depth zero — are marked as
/// generic.
fn declaration_header_tasks(elems: &[Elem], ctx: Ctx) -> Vec<Task> {
    let closers = declaration_header_generic_closers(elems);
    inline_tasks_with_generic_closers(elems, ctx, &closers)
}

fn inline_tasks_with_generic_closers(
    elems: &[Elem],
    ctx: Ctx,
    generic_closers: &[bool],
) -> Vec<Task> {
    let mut tasks = Vec::new();
    let mut previous: Option<Elem> = None;
    let mut line_start = true;
    for (index, elem) in elems.iter().enumerate() {
        if is_comment(elem) {
            if !line_start
                && let Some(previous) = &previous
                && space_between(previous, elem)
            {
                tasks.push(Task::Space);
            }
            tasks.push(Task::Visit(elem.clone(), ctx));
            if matches!(elem.kind(), SyntaxKind::LineComment | SyntaxKind::Shebang) {
                tasks.push(Task::HardLine);
                previous = None;
                line_start = true;
            } else {
                previous = Some(elem.clone());
                line_start = false;
            }
            continue;
        }
        let closes_generic = generic_closers.get(index).copied().unwrap_or(false);
        if !line_start
            && let Some(previous) = &previous
            && !closes_generic
            && space_between(previous, elem)
        {
            tasks.push(Task::Space);
        }
        tasks.push(Task::Visit(elem.clone(), ctx));
        previous = Some(elem.clone());
        line_start = false;
    }
    tasks
}

/// The `>>`/`>>>`/`>` token indices that close an angle run in a type-only
/// node, in source order.
fn type_run_generic_closers(elems: &[Elem]) -> Vec<bool> {
    let mut closers = vec![false; elems.len()];
    let mut angles = 0usize;
    for (index, elem) in elems.iter().enumerate() {
        let Some(text) = elem.text() else { continue };
        if angles > 0 && is_angle_closer(text) {
            closers[index] = true;
        }
        match text {
            "<" => angles += 1,
            ">" => angles = angles.saturating_sub(1),
            ">>" => angles = angles.saturating_sub(2),
            ">>>" => angles = angles.saturating_sub(3),
            _ => {}
        }
    }
    closers
}

/// Mark the closers of the type-parameter list and of parenthesis-depth-zero
/// heritage type arguments in a flat declaration header.
fn declaration_header_generic_closers(elems: &[Elem]) -> Vec<bool> {
    let mut closers = vec![false; elems.len()];
    let mut parens = 0usize;
    let mut brackets = 0usize;
    let mut braces = 0usize;
    let mut index = 0;
    while index < elems.len() {
        let Some(text) = elems[index].text() else {
            index += 1;
            continue;
        };
        match text {
            "(" => parens += 1,
            ")" => parens = parens.saturating_sub(1),
            "[" => brackets += 1,
            "]" => brackets = brackets.saturating_sub(1),
            "{" => braces += 1,
            "}" => braces = braces.saturating_sub(1),
            "<" if parens == 0 && brackets == 0 && braces == 0 => {
                if let Some(close) = matching_angle_close(elems, index)
                    && follows_type_name(elems, index)
                    && type_continuation_after(elems, close)
                {
                    mark_type_run(elems, index, close, &mut closers);
                    index = close + 1;
                    continue;
                }
            }
            _ => {}
        }
        index += 1;
    }
    closers
}

/// The index of the token closing the `<` at `open`, counting `>>`/`>>>` as
/// two/three closers. The scan is bounded by the header slice.
fn matching_angle_close(elems: &[Elem], open: usize) -> Option<usize> {
    let mut angles = 0i32;
    for (index, elem) in elems.iter().enumerate().skip(open) {
        let Some(text) = elem.text() else { continue };
        match text {
            "<" => angles += 1,
            ">" => angles -= 1,
            ">>" => angles -= 2,
            ">>>" => angles -= 3,
            _ => {}
        }
        if angles <= 0 {
            return (index > open && is_angle_closer(text)).then_some(index);
        }
    }
    None
}

/// A `<` opens a generic run only after a type name: an identifier or the
/// closer of an inner type-argument group.
fn follows_type_name(elems: &[Elem], open: usize) -> bool {
    let Some(previous) = previous_significant(elems, open) else {
        return false;
    };
    match previous {
        Elem::Token(token) => {
            matches!(
                token.kind(),
                SyntaxKind::Token(TokenKind::Ident | TokenKind::PrivateIdent)
            ) || is_angle_closer(token.text())
        }
        Elem::Node(_) => false,
    }
}

/// Whether what follows `close` can continue after a type-argument group.
///
/// In particular a following ordinary identifier is the comparison/shift
/// operand (`a < b >> c`), not type syntax, so the `>>` keeps its operator
/// space. Keywords that continue a declaration/type (`extends`, `implements`,
/// `as`, `is`, …) and punctuation are accepted.
fn type_continuation_after(elems: &[Elem], close: usize) -> bool {
    let Some(next) = next_significant(elems, close) else {
        return true;
    };
    match next {
        Elem::Token(token) => matches!(
            token.text(),
            "extends"
                | "implements"
                | "is"
                | "as"
                | "keyof"
                | "typeof"
                | "in"
                | "infer"
                | "readonly"
                | "unique"
                | ","
                | ";"
                | ")"
                | "]"
                | "}"
                | "{"
                | ">"
                | ">>"
                | ">>>"
                | "?"
                | ":"
                | "="
                | "|"
                | "&"
                | "."
                | "["
                | "("
                | "=>"
                | "..."
        ),
        Elem::Node(node) => matches!(
            node.kind(),
            SyntaxKind::TypeAnnotation
                | SyntaxKind::TypeParameterList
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
                | SyntaxKind::TypePredicate
                | SyntaxKind::ThisType
                | SyntaxKind::ParenthesizedType
                | SyntaxKind::LiteralType
                | SyntaxKind::TemplateLiteralType
                | SyntaxKind::TypeLiteral
                | SyntaxKind::ConditionalType
                | SyntaxKind::MappedType
                | SyntaxKind::ImportType
                | SyntaxKind::InferType
                | SyntaxKind::TypeOperator
                | SyntaxKind::TypeArguments
        ),
    }
}

fn mark_type_run(elems: &[Elem], open: usize, close: usize, closers: &mut [bool]) {
    let mut angles = 0usize;
    for (index, elem) in elems.iter().enumerate().take(close + 1).skip(open) {
        let Some(text) = elem.text() else { continue };
        match text {
            "<" => angles += 1,
            _ if is_angle_closer(text) => {
                if angles > 0 {
                    closers[index] = true;
                }
                angles = angles.saturating_sub(angle_closer_count(text));
            }
            _ => {}
        }
    }
}

fn previous_significant(elems: &[Elem], index: usize) -> Option<&Elem> {
    elems[..index].iter().rev().find(|elem| !is_comment(elem))
}

fn next_significant(elems: &[Elem], index: usize) -> Option<&Elem> {
    elems[index + 1..].iter().find(|elem| !is_comment(elem))
}

fn is_angle_closer(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte == b'>')
}

fn angle_closer_count(text: &str) -> usize {
    text.bytes().filter(|byte| *byte == b'>').count()
}

fn space_between(previous: &Elem, next: &Elem) -> bool {
    let previous_text = previous.text();
    let next_text = next.text();

    if previous_text.is_some_and(|text| matches!(text, "," | ";" | ":" | "{"))
        && !matches!(next_text, Some(")" | "]" | "}" | "," | ";"))
    {
        return true;
    }
    if next_text == Some("(") && keyword_before_paren(previous_text, next_text) {
        return true;
    }
    if next_text == Some("{") && matches!(previous_text, Some("import" | "export" | "lazy")) {
        return true;
    }
    // Declaration headers are flat token runs, so `extends { … }` and
    // `T extends { … }` reach this function as two tokens rather than as a
    // TypeLiteral child. A word never glues to the object/type literal brace.
    if next_text == Some("{") && previous_text.is_some() && wordish_end(previous) {
        return true;
    }
    if next_text == Some("@") {
        return true;
    }
    if previous_text.is_some_and(is_assignment_text)
        && !matches!(next_text, Some(")" | "]" | "}" | "," | ";"))
    {
        return true;
    }
    if next_text == Some("}") && !matches!(previous_text, Some("{" | ",")) {
        return true;
    }
    if is_comment(next) {
        return !previous_text.is_some_and(ends_no_space);
    }
    if is_comment(previous) {
        return !next_text.is_some_and(|text| matches!(text, ")" | "]" | "}" | "," | ";" | "."));
    }

    // A declaration header keeps its type parameters as flat tokens rather
    // than a TypeParameterList node (`struct S<T> extends Base<T>`), so the
    // generic closer must not glue itself to the following heritage keyword.
    if previous_text == Some(">") && wordish_start(next) {
        return true;
    }

    if let Some(text) = previous_text {
        if matches!(text, "function" | "get" | "set" | "async") && next_text == Some("*") {
            return false;
        }
        if (text == "function" || text == "yield") && next_text == Some("*") {
            return false;
        }
    }

    if next_text.is_some_and(starts_no_space) && !keyword_before_paren(previous_text, next_text) {
        return false;
    }
    if next.kind() == SyntaxKind::TypeAnnotation
        || matches!(
            next.kind(),
            SyntaxKind::TypeParameterList
                | SyntaxKind::TypeArguments
                | SyntaxKind::ParenthesizedExpression
                | SyntaxKind::ParenthesizedType
                | SyntaxKind::ArrayExpression
                | SyntaxKind::ArrayBindingPattern
                | SyntaxKind::ArrayType
                | SyntaxKind::TupleType
                | SyntaxKind::ObjectExpression
                | SyntaxKind::ObjectBindingPattern
                | SyntaxKind::TypeLiteral
                | SyntaxKind::BlockStatement
                | SyntaxKind::ComputedPropertyName
                | SyntaxKind::ComputedBindingProperty
        )
    {
        // A block after a declaration header keeps its space; the expression
        // and type forms attach to their operator/keyword.
        if next.kind() == SyntaxKind::BlockStatement {
            return true;
        }
        return keyword_before_paren(previous_text, next_text);
    }
    if previous_text.is_some_and(ends_no_space)
        || matches!(
            previous.kind(),
            SyntaxKind::TypeParameterList
                | SyntaxKind::TypeArguments
                | SyntaxKind::ParenthesizedExpression
                | SyntaxKind::ParenthesizedType
        )
    {
        if matches!(
            previous.kind(),
            SyntaxKind::TypeParameterList | SyntaxKind::TypeArguments
        ) && wordish_start(next)
        {
            return true;
        }
        return false;
    }

    if previous_text.is_some_and(|text| text == "}")
        || previous_text.is_some_and(|text| text == ")")
    {
        return wordish_start(next) || next_text.is_some_and(is_operator_text);
    }
    if previous_text.is_some_and(is_operator_text) || next_text.is_some_and(is_operator_text) {
        return true;
    }
    if wordish_end(previous) && wordish_start(next) {
        return true;
    }
    false
}

fn starts_no_space(text: &str) -> bool {
    matches!(
        text,
        "," | ";"
            | "."
            | "?."
            | ")"
            | "]"
            | "}"
            | ":"
            | "?"
            | "!"
            | "("
            | "["
            | "<"
            | ">"
            | "++"
            | "--"
    )
}

fn ends_no_space(text: &str) -> bool {
    matches!(
        text,
        "(" | "[" | "." | "?." | "@" | "<" | ">" | "!" | "~" | "..." | "++" | "--"
    )
}

fn keyword_before_paren(previous: Option<&str>, next: Option<&str>) -> bool {
    if next != Some("(") {
        // `import`/`export` before an object-ish brace, and block headers after
        // a declaration keyword, still need their separating space.
        return matches!(
            previous,
            Some(
                "if" | "for"
                    | "while"
                    | "switch"
                    | "catch"
                    | "with"
                    | "return"
                    | "throw"
                    | "typeof"
                    | "void"
                    | "delete"
                    | "await"
                    | "new"
                    | "function"
                    | "extends"
                    | "implements"
            )
        );
    }
    matches!(
        previous,
        Some(
            "if" | "for"
                | "while"
                | "switch"
                | "catch"
                | "with"
                | "return"
                | "throw"
                | "typeof"
                | "void"
                | "delete"
                | "await"
                | "function"
                | "extends"
                | "implements"
        )
    )
}

fn is_assignment_text(text: &str) -> bool {
    matches!(
        text,
        "=" | "+="
            | "-="
            | "*="
            | "/="
            | "%="
            | "**="
            | "&="
            | "|="
            | "^="
            | "<<="
            | ">>="
            | ">>>="
            | "&&="
            | "||="
            | "??="
    )
}

fn is_operator_text(text: &str) -> bool {
    matches!(
        text,
        "=" | "+"
            | "-"
            | "*"
            | "/"
            | "%"
            | "**"
            | "=="
            | "!="
            | "==="
            | "!=="
            | "<"
            | ">"
            | "<="
            | ">="
            | "&&"
            | "||"
            | "??"
            | "&"
            | "|"
            | "^"
            | "<<"
            | ">>"
            | ">>>"
            | "=>"
            | "+="
            | "-="
            | "*="
            | "/="
            | "%="
            | "**="
            | "&="
            | "|="
            | "^="
            | "<<="
            | ">>="
            | ">>>="
            | "&&="
            | "||="
            | "??="
    )
}

fn wordish_start(elem: &Elem) -> bool {
    match elem {
        Elem::Token(token) => matches!(
            token.kind(),
            SyntaxKind::Token(
                TokenKind::Ident
                    | TokenKind::LazyKeyword
                    | TokenKind::PrivateIdent
                    | TokenKind::Number
                    | TokenKind::BigInt
                    | TokenKind::String
                    | TokenKind::Regex
                    | TokenKind::Template
                    | TokenKind::TemplateHead
                    | TokenKind::TemplateMiddle
                    | TokenKind::TemplateTail
            )
        ),
        Elem::Node(node) => !matches!(
            node.kind(),
            SyntaxKind::TypeAnnotation
                | SyntaxKind::TypeParameterList
                | SyntaxKind::TypeArguments
                | SyntaxKind::ParenthesizedExpression
                | SyntaxKind::ParenthesizedType
                | SyntaxKind::ArrayExpression
                | SyntaxKind::ArrayBindingPattern
                | SyntaxKind::ArrayType
                | SyntaxKind::TupleType
                | SyntaxKind::ObjectExpression
                | SyntaxKind::ObjectBindingPattern
                | SyntaxKind::TypeLiteral
                | SyntaxKind::BlockStatement
                | SyntaxKind::ComputedPropertyName
                | SyntaxKind::ComputedBindingProperty
                | SyntaxKind::TypeAssertionExpression
        ),
    }
}

fn wordish_end(elem: &Elem) -> bool {
    match elem {
        Elem::Token(token) => {
            matches!(
                token.kind(),
                SyntaxKind::Token(
                    TokenKind::Ident
                        | TokenKind::LazyKeyword
                        | TokenKind::PrivateIdent
                        | TokenKind::Number
                        | TokenKind::BigInt
                        | TokenKind::String
                        | TokenKind::Regex
                        | TokenKind::Template
                        | TokenKind::TemplateMiddle
                        | TokenKind::TemplateTail
                )
            ) || token.text() == "}"
                || token.text() == ")"
                || token.text() == "]"
        }
        Elem::Node(node) => !matches!(
            node.kind(),
            SyntaxKind::TypeAnnotation
                | SyntaxKind::TypeParameterList
                | SyntaxKind::TypeArguments
                | SyntaxKind::ParenthesizedExpression
                | SyntaxKind::ParenthesizedType
        ),
    }
}
