//! Typed views over the remaining module-level declaration families
//! `const`/`let`/`var`, `enum`, `namespace`/`module`,
//! `type` and `@interface`.
//!
//! These five families are the last declaration heads `ItemTree` lowering read
//! as raw tokens. The parser keeps each head as a flat token run on the
//! declaration node (name, modifiers, type parameters and, for a variable
//! statement, one `VariableDeclarator` child per binding), so the accessors
//! below read the node's own token run and the child slots it owns. No source
//! is re-lexed, no signature string is reparsed and no green subtree is
//! copied: a view stores one [`NodeRef`] (an arena handle plus the caller's
//! traversal position) and a kind tag.
//!
//! # Zero-behaviour-change contract
//!
//! Batch E's acceptance is that `ItemTree`'s output is **identical** field by
//! field before and after the migration, so this module deliberately keeps the
//! legacy reading rules instead of inventing nicer ones:
//!
//! * the body span is the **first `{` outside parentheses** of the whole
//!   subtree, matched forward by brace depth, and the node end when the closer
//!   never arrives. The container views (§16) split at the *last* `}` instead;
//!   that is a deliberate batch B difference and is **not** reused here,
//!   because an unclosed `enum E { A` must keep answering `{`-to-node-end;
//! * the signature text is the declaration's significant tokens before the
//!   body start, joined with single spaces (the same text `ItemTree` records),
//!   so a body edit cannot change it;
//! * the declared name is the first identifier after the declaration's own
//!   keyword, and a variable's names are its declarators' direct
//!   `BindingIdentifier` heads — destructured declarators stay nameless. A
//!   missing name keeps the empty span at the declaration start.
//!
//! `analysis::item_tree`'s oracle test compares every accessor against the
//! frozen legacy token reading over each family's shapes.

use super::declarations::{DeclarationSpaces, NodeRef, TokenRef};
use crate::green::GreenToken;
use crate::text::TextRange;
use crate::{SyntaxKind, TokenKind};

/// Which module-level declaration family a [`ModuleDecl`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleDeclKind {
    /// `const` / `let` / `var` (one CST kind; the keyword decides).
    Variable,
    Enum,
    /// `namespace Name` and the ArkTS `module Name` alias.
    Namespace,
    TypeAlias,
    /// The ArkTS `@interface Name` annotation declaration.
    Annotation,
}

impl ModuleDeclKind {
    /// The CST node kind this family is written as.
    pub const fn syntax_kind(self) -> SyntaxKind {
        match self {
            Self::Variable => SyntaxKind::VariableDeclaration,
            Self::Enum => SyntaxKind::EnumDeclaration,
            Self::Namespace => SyntaxKind::NamespaceDeclaration,
            Self::TypeAlias => SyntaxKind::TypeAliasDeclaration,
            Self::Annotation => SyntaxKind::AnnotationDeclaration,
        }
    }

    /// The declaration's own keyword words, in the order the parser accepts
    /// them. `const`/`let`/`var` share one node kind, and `module` is the
    /// ArkTS alias of `namespace`.
    const fn keywords(self) -> &'static [&'static str] {
        match self {
            Self::Variable => &["const", "let", "var"],
            Self::Enum => &["enum"],
            Self::Namespace => &["namespace", "module"],
            Self::TypeAlias => &["type"],
            // The annotation keyword is `interface`, after the leading `@`.
            Self::Annotation => &["interface"],
        }
    }
}

/// The keyword of a `const` / `let` / `var` statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariableKind {
    Const,
    Let,
    Var,
}

impl VariableKind {
    /// The keyword this kind is written with.
    pub const fn keyword(self) -> &'static str {
        match self {
            Self::Const => "const",
            Self::Let => "let",
            Self::Var => "var",
        }
    }
}

/// One module-level declaration of the five families above.
#[derive(Debug, Clone)]
pub struct ModuleDecl {
    node: NodeRef,
    kind: ModuleDeclKind,
}

impl ModuleDecl {
    /// The view of a node of one of the five kinds; `None` for every other
    /// node kind. The cast is by node kind, so a damaged head still casts and
    /// its missing pieces answer `None` instead of failing the view.
    pub fn cast(node: NodeRef) -> Option<Self> {
        let kind = match node.syntax().kind() {
            SyntaxKind::VariableDeclaration => ModuleDeclKind::Variable,
            SyntaxKind::EnumDeclaration => ModuleDeclKind::Enum,
            SyntaxKind::NamespaceDeclaration => ModuleDeclKind::Namespace,
            SyntaxKind::TypeAliasDeclaration => ModuleDeclKind::TypeAlias,
            SyntaxKind::AnnotationDeclaration => ModuleDeclKind::Annotation,
            _ => return None,
        };
        Some(Self { node, kind })
    }

    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    pub fn kind(&self) -> ModuleDeclKind {
        self.kind
    }

    /// The meaning spaces this declaration occupies: `const`/`let`/`var` the
    /// value space, `type`/`@interface` the type space, `enum` all three and
    /// `namespace` value + namespace. One table for every declaration kind
    /// ([`DeclarationSpaces::for_kind`]).
    pub fn spaces(&self) -> DeclarationSpaces {
        DeclarationSpaces::for_kind(self.kind.syntax_kind())
    }

    /// The declared name: the first identifier after the declaration's own
    /// keyword. `None` for a variable statement (its names are the
    /// declarators') and for a head whose name the parser could not read.
    pub fn name(&self) -> Option<TokenRef> {
        if self.kind == ModuleDeclKind::Variable {
            return None;
        }
        let span = self.node.elements();
        let mut tokens = span
            .tokens()
            .map(|(_, token)| token)
            .skip_while(|token| !is_word(token, self.kind.keywords()));
        tokens.next()?;
        tokens.find(|token| token.kind() == SyntaxKind::Token(TokenKind::Ident))
    }

    /// The name token's span, or an empty range at the declaration start when
    /// the declaration has no name (the ItemTree nameless contract).
    pub fn name_range(&self) -> TextRange {
        self.name()
            .map(|name| name.range())
            .unwrap_or_else(|| TextRange::empty(self.range().start()))
    }

    /// Whether the declaration is written with an `export` modifier: an
    /// `export` token before the declaration's own keyword.
    pub fn is_exported(&self) -> bool {
        let tokens = self.tokens();
        let Some(keyword) = self.keyword_index(&tokens) else {
            return false;
        };
        tokens[..keyword]
            .iter()
            .any(|(token, _)| is_word_token(token, &["export"]))
    }

    /// Whether the modifiers spell `export default` (the parser folds both into
    /// the declaration node).
    pub fn is_default(&self) -> bool {
        let tokens = self.tokens();
        let Some(keyword) = self.keyword_index(&tokens) else {
            return false;
        };
        tokens[..keyword]
            .iter()
            .enumerate()
            .find(|(_, (token, _))| is_word_token(token, &["export"]))
            .and_then(|(index, _)| tokens.get(index + 1))
            .is_some_and(|(token, _)| is_word_token(token, &["default"]))
    }

    /// The declaration's keyword position in `tokens`, when it has one.
    fn keyword_index(&self, tokens: &[(&GreenToken, TextRange)]) -> Option<usize> {
        tokens
            .iter()
            .position(|(token, _)| is_word_token(token, self.kind.keywords()))
    }

    /// The body span: the first `{` outside parentheses through its matching
    /// `}`, or the node end when the brace never closes. `None` for families
    /// with no body (`const`/`let`/`var`, `type`).
    pub fn body_range(&self) -> Option<TextRange> {
        if matches!(
            self.kind,
            ModuleDeclKind::Variable | ModuleDeclKind::TypeAlias
        ) {
            return None;
        }
        let tokens = self.tokens();
        let mut paren_depth = 0usize;
        let mut open = None;
        let mut open_index = 0usize;
        for (index, (token, range)) in tokens.iter().enumerate() {
            match token.kind() {
                SyntaxKind::Token(TokenKind::LParen) => paren_depth += 1,
                SyntaxKind::Token(TokenKind::RParen) => paren_depth = paren_depth.saturating_sub(1),
                SyntaxKind::Token(TokenKind::LBrace) if paren_depth == 0 => {
                    open = Some(*range);
                    open_index = index;
                    break;
                }
                _ => {}
            }
        }
        let open = open?;
        let mut brace_depth = 0usize;
        for (token, range) in &tokens[open_index..] {
            match token.kind() {
                SyntaxKind::Token(TokenKind::LBrace) => brace_depth += 1,
                SyntaxKind::Token(TokenKind::RBrace) => {
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        return Some(TextRange::new(open.start(), range.end()));
                    }
                }
                _ => {}
            }
        }
        Some(TextRange::new(open.start(), self.range().end()))
    }

    /// The normalised declaration head, whitespace-insensitive: the
    /// declaration's significant tokens before the body, joined by single
    /// spaces. Body edits never reach it; this is the ItemTree signature
    /// contract.
    pub fn signature_text(&self) -> String {
        super::declarations::signature_before_body(
            &self.node,
            self.body_range().map(|body| body.start()),
        )
    }

    /// The keyword of a variable statement; `None` for the other families and
    /// for a damaged statement whose keyword the parser lost.
    pub fn variable_kind(&self) -> Option<VariableKind> {
        if self.kind != ModuleDeclKind::Variable {
            return None;
        }
        self.tokens()
            .iter()
            .find_map(|(token, _)| match token.text() {
                "const" if token.kind() == SyntaxKind::Token(TokenKind::Ident) => {
                    Some(VariableKind::Const)
                }
                "let" if token.kind() == SyntaxKind::Token(TokenKind::Ident) => {
                    Some(VariableKind::Let)
                }
                "var" if token.kind() == SyntaxKind::Token(TokenKind::Ident) => {
                    Some(VariableKind::Var)
                }
                _ => None,
            })
    }

    /// The variable statement's declarators, in source order. Empty for the
    /// other families (their one name is [`name`](Self::name)).
    pub fn declarators(&self) -> Vec<VariableDeclarator> {
        if self.kind != ModuleDeclKind::Variable {
            return Vec::new();
        }
        self.node
            .elements()
            .nodes()
            .filter(|child| child.syntax().kind() == SyntaxKind::VariableDeclarator)
            .map(|child| {
                let binding = child
                    .elements()
                    .nodes()
                    .find(|grandchild| grandchild.syntax().kind() == SyntaxKind::BindingIdentifier);
                let name = binding.and_then(|binding| binding.elements().tokens().next());
                VariableDeclarator {
                    node: child,
                    name: name.map(|(_, token)| token),
                }
            })
            .collect()
    }

    /// The declaration's significant tokens, in document order, with absolute
    /// ranges — the run every accessor above is written over.
    fn tokens(&self) -> Vec<(&GreenToken, TextRange)> {
        crate::tree::significant_tokens(self.node.syntax(), self.range().start())
    }
}

/// One `name = value` declarator of a `const`/`let`/`var` statement.
///
/// The name is the declarator's direct `BindingIdentifier` head; a
/// destructured declarator (`const { a } = …`, `const [a] = …`) has none and
/// keeps the historical nameless entry.
#[derive(Debug, Clone)]
pub struct VariableDeclarator {
    node: NodeRef,
    name: Option<TokenRef>,
}

impl VariableDeclarator {
    pub fn node(&self) -> NodeRef {
        self.node.clone()
    }

    pub fn range(&self) -> TextRange {
        self.node.range()
    }

    pub fn name(&self) -> Option<TokenRef> {
        self.name.clone()
    }

    /// The binding token's span, or an empty range at the declarator start for
    /// a destructured declarator (the ItemTree nameless contract).
    pub fn name_range(&self) -> TextRange {
        self.name
            .as_ref()
            .map(TokenRef::range)
            .unwrap_or_else(|| TextRange::empty(self.range().start()))
    }
}

fn is_word(token: &TokenRef, words: &[&str]) -> bool {
    token.kind() == SyntaxKind::Token(TokenKind::Ident) && words.contains(&token.text())
}

fn is_word_token(token: &GreenToken, words: &[&str]) -> bool {
    token.kind() == SyntaxKind::Token(TokenKind::Ident) && words.contains(&token.text())
}
