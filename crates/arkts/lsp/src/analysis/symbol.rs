//! Symbols extracted from the AST by the binder (document-symbol backbone).

use crate::text::TextRange;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SymbolKind {
    Function,
    Class,
    Struct,
    Interface,
    Annotation,
    Enum,
    EnumMember,
    Field,
    Const,
    Let,
    Var,
    TypeAlias,
    Namespace,
    Module,
    Import,
    /// A function/method parameter or a catch binding, bound in the
    /// enclosing function-body or catch scope.
    Parameter,
    /// A function/method type parameter (`function f<T>(…)`), bound in the
    /// function-body scope's type space.
    TypeParameter,
}

/// Which of TypeScript's two declaration spaces an identifier *occurrence*
/// occupies. A name may be declared once per space, and a declaration may
/// live in both (`class C` is a value and a type); a lookup only ever answers
/// declarations whose [`SymbolKind::accepts`] the occurrence's namespace.
///
/// The namespace of an occurrence is a property of its *syntax*, not of the
/// declarations in scope: it comes from the concrete syntax tree
/// ([`crate::analysis::namespace::NamespaceIndex`]) — an identifier inside a
/// type annotation, a type parameter list, or a type declaration is a `Type`
/// occurrence, everything else is a `Value` occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Namespace {
    /// A type position (`x: T`, `<T>`, `let y: T`, `type A = B`), where only
    /// type-space declarations — interfaces, type aliases, type parameters,
    /// and the type meaning of classes/enums — are visible.
    Type,
    /// A value position (an expression, a binding name, a parameter name),
    /// where only value-space declarations are visible.
    Value,
}

/// Selected LSP detail text for symbol kinds.
impl SymbolKind {
    /// The stable lowercase name used by `hapx code symbol --kind` and the
    /// search result document.
    pub fn as_str(self) -> &'static str {
        match self {
            SymbolKind::Function => "function",
            SymbolKind::Class => "class",
            SymbolKind::Struct => "struct",
            SymbolKind::Interface => "interface",
            SymbolKind::Annotation => "annotation",
            SymbolKind::Enum => "enum",
            SymbolKind::EnumMember => "enum-member",
            SymbolKind::Field => "field",
            SymbolKind::Const => "const",
            SymbolKind::Let => "let",
            SymbolKind::Var => "var",
            SymbolKind::TypeAlias => "type",
            SymbolKind::Namespace => "namespace",
            SymbolKind::Module => "module",
            SymbolKind::Import => "import",
            SymbolKind::Parameter => "parameter",
            SymbolKind::TypeParameter => "type-parameter",
        }
    }

    /// Parse [`as_str`](Self::as_str)'s spelling. `method` is accepted as an
    /// alias for `function` because a class method and a function share one
    /// binder kind.
    pub fn from_name(name: &str) -> Option<SymbolKind> {
        Some(match name {
            "function" | "method" => SymbolKind::Function,
            "class" => SymbolKind::Class,
            "struct" => SymbolKind::Struct,
            "interface" => SymbolKind::Interface,
            "annotation" => SymbolKind::Annotation,
            "enum" => SymbolKind::Enum,
            "enum-member" => SymbolKind::EnumMember,
            "field" => SymbolKind::Field,
            "const" => SymbolKind::Const,
            "let" => SymbolKind::Let,
            "var" => SymbolKind::Var,
            "type" => SymbolKind::TypeAlias,
            "namespace" => SymbolKind::Namespace,
            "module" => SymbolKind::Module,
            "import" => SymbolKind::Import,
            "parameter" => SymbolKind::Parameter,
            "type-parameter" => SymbolKind::TypeParameter,
            _ => return None,
        })
    }

    pub fn detail(&self) -> &'static str {
        match self {
            SymbolKind::Function => "function",
            SymbolKind::Class => "class",
            SymbolKind::Struct => "struct",
            SymbolKind::Interface => "interface",
            SymbolKind::Annotation => "annotation",
            SymbolKind::Enum => "enum",
            SymbolKind::EnumMember => "enum member",
            SymbolKind::Field => "field",
            SymbolKind::Const => "const",
            SymbolKind::Let => "let",
            SymbolKind::Var => "var",
            SymbolKind::TypeAlias => "type",
            SymbolKind::Namespace => "namespace",
            SymbolKind::Module => "module",
            SymbolKind::Import => "import",
            SymbolKind::Parameter => "parameter",
            SymbolKind::TypeParameter => "type parameter",
        }
    }

    /// Whether a declaration of this kind is visible to an occurrence in
    /// `namespace`.
    ///
    /// Type-only declarations (interfaces, type aliases, type parameters) are
    /// invisible in value positions, and value-only declarations
    /// (`let`/`const`/`var`, parameters, functions, fields, enum members) are
    /// invisible in type positions — the property that keeps
    /// `function f<T>(x: T) { let T = 1; }`'s two `T` symbols apart. Classes,
    /// structs, enums, annotations, namespaces, and import bindings declare a
    /// name in both spaces, so they answer either occurrence.
    pub const fn accepts(self, namespace: Namespace) -> bool {
        match namespace {
            Namespace::Type => matches!(
                self,
                SymbolKind::Class
                    | SymbolKind::Struct
                    | SymbolKind::Interface
                    | SymbolKind::Annotation
                    | SymbolKind::Enum
                    | SymbolKind::EnumMember
                    | SymbolKind::TypeAlias
                    | SymbolKind::Namespace
                    | SymbolKind::Module
                    | SymbolKind::Import
                    | SymbolKind::TypeParameter
            ),
            Namespace::Value => matches!(
                self,
                SymbolKind::Function
                    | SymbolKind::Class
                    | SymbolKind::Struct
                    | SymbolKind::Annotation
                    | SymbolKind::Enum
                    | SymbolKind::EnumMember
                    | SymbolKind::Field
                    | SymbolKind::Const
                    | SymbolKind::Let
                    | SymbolKind::Var
                    | SymbolKind::Namespace
                    | SymbolKind::Module
                    | SymbolKind::Import
                    | SymbolKind::Parameter
            ),
        }
    }
}

/// A resolved declaration symbol with its children.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    pub range: TextRange,
    pub name_range: TextRange,
    /// The identity of the *declaration group* this symbol belongs to: the
    /// [`name_range`](Self::name_range) of the group's first declaration.
    ///
    /// Two declarations sharing one identity are one symbol to the
    /// navigation features (`definition`, `references`,
    /// `documentHighlight`, `rename`): a same-scope `function` overload
    /// group — every signature plus the implementation
    /// ([`crate::analysis::scope::bind_module`]'s overload merge) — and
    /// every `var` merged into one binding
    /// ([`crate::analysis::scope::hoist_vars`]). A declaration that stands
    /// alone is its own group, so `identity == name_range`.
    ///
    /// The identity is deliberately a field of its own rather than a rewrite
    /// of `name_range`: the latter spells the declaration's *own* token, and
    /// document symbols, hover, completion, and the binder's duplicate-name
    /// diagnostics must keep pointing at the token the declaration owns
    /// while rename and references reach the whole group.
    pub identity: TextRange,
    pub children: Vec<Symbol>,
    /// Decorator names applied to this symbol (e.g. `Component`, `Entry`).
    pub decorators: Vec<String>,
}
