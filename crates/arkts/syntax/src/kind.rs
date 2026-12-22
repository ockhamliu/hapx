//! Backend-independent kinds used by the lossless concrete syntax tree.

use super::lexer::TokenKind;

/// A node or token kind in the ArkTS concrete syntax tree.
///
/// Grammar node variants will grow as productions migrate to the event
/// parser. `Token` preserves the existing lexer's precise token kind during
/// that migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxKind {
    SourceFile,
    Error,
    ImportDeclaration,
    /// A static ETS package declaration: `package a.b;`.
    ///
    /// Only the explicit [`crate::LanguageMode::EtsStatic`] grammar produces
    /// this node; ordinary ArkTS 1.1/TypeScript/JavaScript keep reading
    /// `package` as an identifier.
    PackageDeclaration,
    ExportDeclaration,
    /// `export = <expression>;` (the TypeScript `ExportAssignment` written
    /// with `=` rather than `default`; ra-architecture §2.6 module syntax).
    ExportAssignment,
    FunctionDeclaration,
    /// `function name?(params) { ... }` in expression position.
    FunctionExpression,
    VariableDeclaration,
    VariableDeclarator,
    BindingIdentifier,
    ObjectBindingPattern,
    ArrayBindingPattern,
    BindingElement,
    ObjectBindingProperty,
    ComputedBindingProperty,
    BindingRestElement,
    BindingDefaultValue,
    ArrayBindingHole,
    ClassDeclaration,
    /// `<heritage>?` `class` in *expression* position (`const C = class
    /// extends Base implements Iface { m() {} }`).
    ///
    /// Same shape as [`SyntaxKind::ClassDeclaration`]: the header is a flat
    /// token run (`class`, optional name, type-parameter list, heritage
    /// clauses) followed by the body brace group and the member list. The
    /// members reuse the declaration's member parsing path, so a class
    /// expression's members are exactly a class declaration's.
    ClassExpression,
    StructDeclaration,
    InterfaceDeclaration,
    AnnotationDeclaration,
    /// One `@Name` or `@Name(argument)` annotation use.
    ///
    /// The explicit static ETS grammar builds this node so annotation
    /// arguments are structured expressions a later validation pass can read.
    /// Ordinary ArkTS 1.1, TypeScript and JavaScript keep decorators as a flat
    /// token run on the decorated item.
    Decorator,
    EnumDeclaration,
    /// The `: type` annotation a static ETS enum declares its underlying type
    /// with (`enum E: byte { … }`). Holds the colon and the type annotation.
    EnumUnderlyingType,
    EnumMember,
    FieldDeclaration,
    /// `[expr]` member name (TypeScript `ComputedPropertyName`), used by
    /// class/struct/interface members.
    ComputedPropertyName,
    TypeAliasDeclaration,
    NamespaceDeclaration,
    IdentifierExpression,
    LiteralExpression,
    ParenthesizedExpression,
    ArrayExpression,
    ObjectExpression,
    /// One `key: value` object-literal element.
    ///
    /// Children: the key as a direct token (`Ident`, `String` or `Number`) or a
    /// [`SyntaxKind::ComputedPropertyName`] node, the `:` token, then the value
    /// as a child **node** produced by the expression grammar (so the value is
    /// a real expression, never a flat token run). The key declares the
    /// property and never reads a binding; the value is an ordinary value
    /// expression.
    PropertyAssignment,
    /// One shorthand object-literal element (`{ key }`, and the tolerated
    /// CoverInitializedName `{ key = <expr> }`).
    ///
    /// Children: the key `Ident` token directly, then — only in the default
    /// form — the `=` token and the default value as a child **node**. The key
    /// token is both the property name and a **read** of the binding it names.
    ShorthandPropertyAssignment,
    PrefixUnaryExpression,
    YieldExpression,
    PostfixUpdateExpression,
    NonNullExpression,
    BinaryExpression,
    ConditionalExpression,
    AssignmentExpression,
    SequenceExpression,
    ArrowFunctionExpression,
    NewExpression,
    /// A static ETS class instance creation (`new Value()`, `new Value`).
    ///
    /// The constructed type and optional argument list are the node's children.
    /// Only the explicit [`crate::LanguageMode::EtsStatic`] grammar produces
    /// it; every other mode keeps [`SyntaxKind::NewExpression`].
    EtsNewClassInstanceExpression,
    /// A static ETS one-dimensional array creation (`new int[3]`).
    EtsNewArrayInstanceExpression,
    /// A static ETS array creation with two or more dimensions
    /// (`new int[2][3]`).
    EtsNewMultiDimArrayInstanceExpression,
    /// A static ETS `instanceof` expression whose right operand is a type.
    EtsInstanceOfExpression,
    /// A static ETS trailing-block expression: a call followed by a braced
    /// block (`withParam(5) { work() }`).
    ///
    /// In an ArkUI 1.2 component context the same bytes become an
    /// [`SyntaxKind::EtsComponentExpression`] instead.
    EtsTrailingBlockExpression,
    /// A static ETS leading-dot attribute chain (`.fontSize(16)`), the body
    /// form of an `@Extend` or `@Styles` function.
    EtsLeadingDotExpression,
    TemplateExpression,
    TaggedTemplateExpression,
    SpreadElement,
    TypeAnnotation,
    TypeParameterList,
    TypeParameter,
    TypeReference,
    QualifiedType,
    GenericType,
    ArrayType,
    IndexedAccessType,
    TupleType,
    UnionType,
    IntersectionType,
    FunctionType,
    ConstructorType,
    TypePredicate,
    ThisType,
    ParenthesizedType,
    LiteralType,
    TemplateLiteralType,
    TypeLiteral,
    TypePropertySignature,
    TypeMethodSignature,
    TypeAccessorSignature,
    TypeCallSignature,
    TypeConstructSignature,
    TypeIndexSignature,
    ConditionalType,
    MappedType,
    MappedTypeParameter,
    MappedTypeValue,
    ImportType,
    InferType,
    TypeOperator,
    TypeAssertionExpression,
    SatisfiesExpression,
    CallExpression,
    /// The `<…>` group carrying a call/new expression's explicit type
    /// arguments (`f<number>(1)`, `new C<number>()`, `` f<string>`tpl` ``).
    /// Grouped into a node (TypeScript's `SyntaxList` of type arguments) so
    /// the group is neither an expression nor a statement for the lowering
    /// passes, which keeps a call's callee and arguments in place.
    TypeArguments,
    /// A bare instantiation expression: a left-hand-side expression followed
    /// by explicit type arguments and nothing that could be a call
    /// (`f<number>;`, TypeScript's `ExpressionWithTypeArguments`).
    ExpressionWithTypeArguments,
    MemberExpression,
    ElementAccessExpression,
    OptionalChainExpression,
    ErrorExpression,
    EtsComponentExpression,
    BlockStatement,
    EmptyStatement,
    ExpressionStatement,
    ReturnStatement,
    ThrowStatement,
    IfStatement,
    WhileStatement,
    DoWhileStatement,
    ForStatement,
    ForInStatement,
    ForOfStatement,
    SwitchStatement,
    SwitchCase,
    TryStatement,
    CatchClause,
    FinallyClause,
    BreakStatement,
    ContinueStatement,
    LabeledStatement,
    DebuggerStatement,
    WithStatement,
    Whitespace,
    LineComment,
    BlockComment,
    Shebang,
    Token(TokenKind),
}

impl SyntaxKind {
    pub const fn is_trivia(self) -> bool {
        matches!(
            self,
            SyntaxKind::Whitespace
                | SyntaxKind::LineComment
                | SyntaxKind::BlockComment
                | SyntaxKind::Shebang
        )
    }

    pub const fn is_declaration(self) -> bool {
        matches!(
            self,
            SyntaxKind::ImportDeclaration
                | SyntaxKind::PackageDeclaration
                | SyntaxKind::ExportDeclaration
                | SyntaxKind::FunctionDeclaration
                | SyntaxKind::VariableDeclaration
                | SyntaxKind::ClassDeclaration
                | SyntaxKind::StructDeclaration
                | SyntaxKind::InterfaceDeclaration
                | SyntaxKind::AnnotationDeclaration
                | SyntaxKind::EnumDeclaration
                | SyntaxKind::EnumMember
                | SyntaxKind::FieldDeclaration
                | SyntaxKind::TypeAliasDeclaration
                | SyntaxKind::NamespaceDeclaration
        )
    }

    /// Whether this node is a **statement**: an element of a statement list
    /// (a block, a function body, a module).
    ///
    /// Declarations are statements too — a function body's item list holds both
    /// — so a consumer that enumerates a statement list accepts
    /// [`is_declaration`](Self::is_declaration) as well. This is the
    /// classification half of [`crate::typed_ast::statements::Statement`]; the
    /// node kinds here are exactly the ones parser contexts emit as
    /// statement-list elements.
    pub const fn is_statement(self) -> bool {
        matches!(
            self,
            SyntaxKind::BlockStatement
                | SyntaxKind::EmptyStatement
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
                | SyntaxKind::SwitchCase
                | SyntaxKind::TryStatement
                | SyntaxKind::CatchClause
                | SyntaxKind::FinallyClause
                | SyntaxKind::BreakStatement
                | SyntaxKind::ContinueStatement
                | SyntaxKind::LabeledStatement
                | SyntaxKind::DebuggerStatement
                | SyntaxKind::WithStatement
        )
    }

    /// Whether this **container** node holds pure type syntax, so every
    /// identifier inside it is a type-space occurrence (the analysis layer's
    /// namespace index records them that way).
    ///
    /// Type *productions* are not listed: [`crate::typed_ast::TypeExpr`] owns
    /// that classification, including the two shapes whose operands are values
    /// (`typeof <expression>` and a type predicate's subject). This table
    /// answers the containers that are not themselves a `TypeExpr` — an
    /// annotation, a type-parameter list/parameter, the three type
    /// declarations, and a type-argument group.
    ///
    /// A type declaration node counts as a whole: `type A = B;` and
    /// `interface I { … }` name their subject in the type space and their
    /// bodies are types throughout. Value-carrying kinds deliberately do not:
    /// a class/struct/enum *declaration* names a value (its type meaning is
    /// the same symbol, which knows both spaces on its own), a heritage
    /// clause's `extends`/`implements` expression is a value.
    pub const fn opens_type_namespace(self) -> bool {
        matches!(
            self,
            SyntaxKind::TypeAnnotation
                | SyntaxKind::TypeParameterList
                | SyntaxKind::TypeParameter
                | SyntaxKind::TypeAliasDeclaration
                | SyntaxKind::InterfaceDeclaration
                | SyntaxKind::AnnotationDeclaration
                | SyntaxKind::TypeArguments
        )
    }
}
