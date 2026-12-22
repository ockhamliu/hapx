//! CST/AST for the fault-tolerant parser.
//!
//! This AST is the contract between `syntax` and `analysis`/`features`; the
//! parser backend may change (design §11) without changing these types.

use crate::text::{TextPosition, TextRange};

/// Parsed module: top-level items plus brace-group spans for folding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Module {
    pub items: Vec<Item>,
    /// Brace-group spans (`{...}`) suitable for folding ranges, in source
    /// order. Includes struct/class/function bodies and nested blocks.
    pub folds: Vec<TextRange>,
    /// Every `import('…')` written in **expression** position, in source
    /// order.
    ///
    /// An expression-position dynamic import is not a top-level item and
    /// declares no binding, so it is not `items`' business. It is recorded here
    /// because the *import resolver's* consumers — the loader's closure walk
    /// and the module graph — need one extraction of "which modules does this
    /// file name", and the outline is where that record already lives. The
    /// clause walk (`analysis::item_tree`) is deliberately **not** involved: a
    /// dynamic import binds no name, so it must not appear as an import
    /// binding. See [`DynamicImport`] for the shapes that are and are not
    /// statically resolvable.
    pub dynamic_imports: Vec<DynamicImport>,
}

impl Module {
    pub fn empty() -> Module {
        Module {
            items: Vec::new(),
            folds: Vec::new(),
            dynamic_imports: Vec::new(),
        }
    }
}

/// One `import('…')` expression in expression position.
///
/// The reader records the shape, not an answer: whether the specifier is a
/// string literal is [`specifier`](Self::specifier), and resolution is the
/// consumer's shared import ladder. A non-literal
/// argument — a template, a variable, a call, a second argument — is recorded
/// with `specifier: None` so the consumer can *fail closed* on it instead of
/// guessing a target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicImport {
    /// The whole expression span, `import(…)` (to the closing paren when one
    /// is written, else to the end of the `import` token).
    pub range: TextRange,
    /// The single string-literal argument, when the call is exactly
    /// `import(<string literal>)`.
    pub specifier: Option<DynamicImportSpecifier>,
}

/// The string-literal argument of a [`DynamicImport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicImportSpecifier {
    /// The literal's value: the specifier text with its quotes removed.
    pub text: String,
    /// The literal token's own span, quotes included — the span a caret on the
    /// specifier is read against and the span the module-graph edge records.
    pub range: TextRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ItemKind {
    /// `import ... from "..."` or side-effect import.
    Import,
    /// A static ETS package declaration: `package a.b;`.
    ///
    /// It declares the module's package identity rather than a binding, so
    /// [`Item::name`] is the dotted name exactly as written and
    /// [`Item::name_range`] covers that dotted run. Only the explicit
    /// [`crate::LanguageMode::EtsStatic`] grammar produces it.
    Package,
    /// `export { a, b }` / `export * from "..."` list (other exports are a
    /// modifier on the declared item: see [`Item::is_export`]).
    Export,
    /// `export = <expression>;` (the TypeScript `ExportAssignment` with
    /// `isExportEquals`). It declares no name, so it contributes no binding,
    /// no merging shape, and no named export-table entry.
    ExportAssignment,
    /// `function name(...) {...}` (or shorthand method).
    Function,
    /// `const name = ...` / within a struct body: property assignment.
    Const,
    /// `let name = ...`.
    Let,
    /// `var name = ...`.
    Var,
    /// `class Name {...}`.
    Class,
    /// A class *expression* (`const C = class extends Base { m() {} }`): the
    /// class declaration's member structure in expression position.
    ///
    /// The parser attaches it to the item whose expression contains it (the
    /// declarator list, statement, or member), exactly like an arrow or
    /// function-expression body. It declares nothing in the enclosing scope:
    /// its own name, when it has one, is scoped to the class body alone (the
    /// analysis scope binder owns that rule).
    ClassExpression,
    /// An object *literal* (`const f = { make(): Box { … } }`): the literal's
    /// named methods as member items, in source order.
    ///
    /// The parser attaches it to the **declarator whose initializer it is** —
    /// and only when the literal *is* that initializer expression, so a literal
    /// merely contained in one (a call argument, a parenthesized expression, a
    /// conditional branch, an array element, a trailing `as`/`satisfies`
    /// assertion) is not attached at all. The literal's methods are therefore
    /// reachable from the declaration that holds them and from nowhere else. It
    /// declares no name of its own: the members carry the names, and the binder
    /// binds them as the declarator's `SymbolKind::Function` children
    /// (the analysis scope binder), exactly as a class body's methods are
    /// bound.
    ///
    /// Everything else a literal holds is an **expression**, not a declaration
    /// of it: a `key: value` pair, a shorthand, a spread, and a nested
    /// literal's own methods (which belong to the *property*, a shape this
    /// layer does not model, so `f.make` never names a member of `f.a`). None
    /// of those is recorded here.
    ObjectLiteral,
    /// `struct Name {...}` (ArkTS).
    Struct,
    /// `interface Name {...}`.
    Interface,
    /// ArkTS annotation declaration: `@interface Name {...}`.
    Annotation,
    /// `enum Name {...}`.
    Enum,
    /// Enum member: `Name` or `Name = value`.
    EnumMember,
    /// Field/member declaration inside a class/struct/interface body.
    Field,
    /// `type Name = ...`.
    TypeAlias,
    /// `namespace Name {...}` / `module Name {...}`.
    Namespace,
    /// `( ... ) => ...` / inline arrow function expression.
    ArrowFunction,
    /// Trailing-lambda or other call expression statement, e.g.
    /// `Column() { ... }` (declarative UI).
    Call,
    /// A `{ ... }` block statement.
    Block,
    /// Expression statement that was not classified (recovered).
    Statement,
    /// Anything else the parser recovered without crashing.
    Expression,
}

impl ItemKind {
    /// Every variant, in the order [`tag`](Self::tag) numbers them.
    ///
    /// The list is the **single source of the numbering**: [`tag`](Self::tag)
    /// is an exhaustive match over it, so adding a variant fails to compile
    /// until it is listed here and in `tag`, and the round-trip test below
    /// pins the correspondence.
    pub const ALL: [ItemKind; 24] = [
        ItemKind::Import,
        ItemKind::Export,
        ItemKind::ExportAssignment,
        ItemKind::Function,
        ItemKind::Const,
        ItemKind::Let,
        ItemKind::Var,
        ItemKind::Class,
        ItemKind::ClassExpression,
        ItemKind::ObjectLiteral,
        ItemKind::Struct,
        ItemKind::Interface,
        ItemKind::Annotation,
        ItemKind::Enum,
        ItemKind::EnumMember,
        ItemKind::Field,
        ItemKind::TypeAlias,
        ItemKind::Namespace,
        ItemKind::ArrowFunction,
        ItemKind::Call,
        ItemKind::Block,
        ItemKind::Statement,
        ItemKind::Expression,
        ItemKind::Package,
    ];

    /// A stable one-byte tag for an on-disk format.
    ///
    /// The tag is part of the persistent public-surface index's schema: a
    /// variant's number must never change once published, which is why the
    /// numbering is written out here rather than derived from the declaration
    /// order (`ALL` and this match are the two places that must agree, and the
    /// round-trip test holds them together).
    pub const fn tag(self) -> u8 {
        match self {
            ItemKind::Import => 1,
            ItemKind::Package => 24,
            ItemKind::Export => 2,
            ItemKind::ExportAssignment => 3,
            ItemKind::Function => 4,
            ItemKind::Const => 5,
            ItemKind::Let => 6,
            ItemKind::Var => 7,
            ItemKind::Class => 8,
            ItemKind::ClassExpression => 9,
            ItemKind::ObjectLiteral => 10,
            ItemKind::Struct => 11,
            ItemKind::Interface => 12,
            ItemKind::Annotation => 13,
            ItemKind::Enum => 14,
            ItemKind::EnumMember => 15,
            ItemKind::Field => 16,
            ItemKind::TypeAlias => 17,
            ItemKind::Namespace => 18,
            ItemKind::ArrowFunction => 19,
            ItemKind::Call => 20,
            ItemKind::Block => 21,
            ItemKind::Statement => 22,
            ItemKind::Expression => 23,
        }
    }

    /// The variant a [`tag`](Self::tag) names, or `None` for a byte this schema
    /// does not define (a corrupt or newer file).
    pub const fn from_tag(tag: u8) -> Option<ItemKind> {
        match tag {
            1 => Some(ItemKind::Import),
            24 => Some(ItemKind::Package),
            2 => Some(ItemKind::Export),
            3 => Some(ItemKind::ExportAssignment),
            4 => Some(ItemKind::Function),
            5 => Some(ItemKind::Const),
            6 => Some(ItemKind::Let),
            7 => Some(ItemKind::Var),
            8 => Some(ItemKind::Class),
            9 => Some(ItemKind::ClassExpression),
            10 => Some(ItemKind::ObjectLiteral),
            11 => Some(ItemKind::Struct),
            12 => Some(ItemKind::Interface),
            13 => Some(ItemKind::Annotation),
            14 => Some(ItemKind::Enum),
            15 => Some(ItemKind::EnumMember),
            16 => Some(ItemKind::Field),
            17 => Some(ItemKind::TypeAlias),
            18 => Some(ItemKind::Namespace),
            19 => Some(ItemKind::ArrowFunction),
            20 => Some(ItemKind::Call),
            21 => Some(ItemKind::Block),
            22 => Some(ItemKind::Statement),
            23 => Some(ItemKind::Expression),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decorator {
    /// Decorator name without `@`, e.g. `Component` for `@Component(...)`.
    pub name: String,
    /// Full decorator span including `@`.
    pub range: TextRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingKind {
    Identifier,
    ObjectPattern,
    ArrayPattern,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub kind: BindingKind,
    pub name: Option<String>,
    pub name_range: Option<TextRange>,
    pub range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parameter {
    pub binding: Binding,
    pub range: TextRange,
    pub decorators: Vec<Decorator>,
    pub is_rest: bool,
    pub is_optional: bool,
    pub type_range: Option<TextRange>,
    pub initializer_range: Option<TextRange>,
    /// Visibility modifier retained for TypeScript constructor parameter
    /// properties. Ordinary parameters use `None`.
    pub visibility: Option<ParameterVisibility>,
    pub is_readonly: bool,
    pub is_override: bool,
    /// Leaf binding targets recorded when `binding` is an object/array
    /// pattern (`{ x, y: z, [k]: w }` → `x`, `z`, `w`; `...rest` after a
    /// pattern is its own parameter). Identifiers keep the list empty —
    /// their single target is `binding.name`. The binder binds each target
    /// as a parameter of the function-body scope (gap plan §5.9 leftovers).
    pub binding_targets: Vec<(String, TextRange)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterVisibility {
    Public,
    Protected,
    Private,
}

/// Which accessor keyword a `get`/`set` member was declared with. A `get`/`set`
/// pair sharing one name is a single property; the binder keeps the pair silent
/// while accessor-vs-field/method conflicts are duplicates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessorKind {
    /// `get name() { ... }`.
    Get,
    /// `set name(value) { ... }`.
    Set,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionSignature {
    /// Span from `(` through `)`, or through the recovery point when `)` is
    /// missing. For a type alias (which has no parameter list) this is the
    /// `<...>` type parameter list span.
    pub parameters_range: TextRange,
    pub parameters: Vec<Parameter>,
    /// Accessor keyword for a class/struct member written with a leading
    /// `get`/`set` (`None` for plain functions and methods; the `get`/`set`
    /// words only read as accessors in member position). Recorded so the
    /// binder can keep a `get`/`set` pair silent while diagnosing
    /// accessor-vs-field/method duplicates (gap plan §5.9 leftovers).
    pub accessor: Option<AccessorKind>,
    /// Declared type parameter names (`function f<T, U>(...)` /
    /// `type A<T> = ...`), in source order. Recorded so the binder and the
    /// outline can see generic names; constraints and defaults stay in the
    /// CST.
    pub type_parameters: Vec<TypeParameter>,
}

/// A declared type parameter name with its name span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeParameter {
    pub name: String,
    pub name_range: TextRange,
}

/// A parsed item. `range` covers the full span (including decorators and any
/// leading modifier keywords such as `export`); `body_range` covers the
/// brace group for items with bodies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub kind: ItemKind,
    /// Declared name for declarations; `None` for expressions/statements.
    pub name: Option<String>,
    /// Span of the name token when present.
    pub name_range: Option<TextRange>,
    /// Full span.
    pub range: TextRange,
    /// Brace body span (struct/class/function/interface/enum/namespace/block).
    /// For statements record their `(...)` head span here instead, as the
    /// binder's loop-scope marker; plain statements keep `None`.
    pub body_range: Option<TextRange>,
    /// `export` modifier on the declaration.
    pub is_export: bool,
    /// Decorators applied to this item.
    pub decorators: Vec<Decorator>,
    /// Nested items: struct/class/interface members, enum members,
    /// namespace/block/function bodies, control-flow bodies (`if`/`while`/
    /// `do`/`for`/`switch`/`try`/`with`, in source order: for-head
    /// declarations come before the loop body, try blocks before the catch
    /// clause and the finally block), and — for `const`/`let`/`var`/field
    /// declarations — one item per declarator of a multi-declarator list.
    pub members: Vec<Item>,
    /// Imported names for `Import` items (`import { A, B } from ...`).
    pub import_names: Vec<String>,
    /// Exported names for `Export` list items.
    pub export_names: Vec<String>,
    /// Module specifier for `Import`/`Export from` items.
    pub module_specifier: Option<String>,
    /// Structured function/method parameters. Type aliases with type
    /// parameters carry their `<...>` names here (see
    /// [`FunctionSignature::type_parameters`]); other item kinds use `None`.
    pub signature: Option<FunctionSignature>,
}

impl Item {
    pub fn module_path(&self) -> Option<&str> {
        self.module_specifier.as_deref()
    }

    pub fn has_decorator(&self, name: &str) -> bool {
        self.decorators.iter().any(|d| d.name == name)
    }

    /// Move **every** range this item and its members carry by `offset` bytes.
    ///
    /// An outline item is a set of byte ranges into one source text, so moving
    /// the item in that text is one recursive rewrite of all of them — not just
    /// `range`. The walk is here, in the type that owns the fields, because a
    /// partial move (the item's own `range` but not a parameter's `range`) is
    /// exactly the kind of quietly-wrong state a caller cannot see.
    ///
    /// `offset` is signed because an edit can move an item's start earlier as
    /// well as later; ranges are rebuilt from their lengths, so a move can
    /// never silently resize one.
    pub fn translate_ranges(&mut self, offset: isize) {
        self.range = shift(self.range, offset);
        self.name_range = self.name_range.map(|range| shift(range, offset));
        self.body_range = self.body_range.map(|range| shift(range, offset));
        for decorator in &mut self.decorators {
            decorator.range = shift(decorator.range, offset);
        }
        for member in &mut self.members {
            member.translate_ranges(offset);
        }
        if let Some(signature) = &mut self.signature {
            signature.parameters_range = shift(signature.parameters_range, offset);
            for parameter in &mut signature.parameters {
                parameter.range = shift(parameter.range, offset);
                parameter.type_range = parameter.type_range.map(|range| shift(range, offset));
                parameter.initializer_range = parameter
                    .initializer_range
                    .map(|range| shift(range, offset));
                for target in &mut parameter.binding_targets {
                    target.1 = shift(target.1, offset);
                }
                translate_binding(&mut parameter.binding, offset);
            }
            for type_parameter in &mut signature.type_parameters {
                type_parameter.name_range = shift(type_parameter.name_range, offset);
            }
        }
    }

    /// A nameless leaf item (no members, no signature) whose `name`/`name_range`
    /// come from `binding` — patterns have no single name. Used for the
    /// declarator and catch-binding member items the binder consumes
    /// (gap plan §7 item 3).
    pub fn binding_leaf(kind: ItemKind, range: TextRange, binding: &Binding) -> Item {
        Item {
            kind,
            name: binding.name.clone(),
            name_range: binding.name_range,
            range,
            body_range: None,
            is_export: false,
            decorators: Vec::new(),
            members: Vec::new(),
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        }
    }

    /// One named leaf of a destructuring binding target (`{ a, b: c }` →
    /// `a`, `c`): a member item of the declarator that carries the pattern,
    /// bound by the binder as a declaration of the declarator's own kind
    /// (gap plan §7 item 3 pattern coverage).
    pub fn named_leaf(
        kind: ItemKind,
        range: TextRange,
        name: String,
        name_range: TextRange,
    ) -> Item {
        Item {
            kind,
            name: Some(name),
            name_range: Some(name_range),
            range,
            body_range: None,
            is_export: false,
            decorators: Vec::new(),
            members: Vec::new(),
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        }
    }

    /// The [`ItemKind::ObjectLiteral`] container a declarator's initializer
    /// carries: the literal's own `{ … }` span and its named method items, in
    /// source order. Nameless by construction — the methods carry the names —
    /// and bodiless, because the braces are the literal's span rather than a
    /// callable's body.
    pub fn object_literal(range: TextRange, methods: Vec<Item>) -> Item {
        Item {
            kind: ItemKind::ObjectLiteral,
            name: None,
            name_range: None,
            range,
            body_range: None,
            is_export: false,
            decorators: Vec::new(),
            members: methods,
            import_names: Vec::new(),
            export_names: Vec::new(),
            module_specifier: None,
            signature: None,
        }
    }
}

/// Move one range by `offset` bytes, rebuilding it from its own length.
///
/// `TextRange::new` panics on an inverted range, which is the property worth
/// keeping: a move that would push an end before its start is a bug in the
/// caller's arithmetic and is caught here rather than becoming a range that
/// silently addresses the wrong text. Every range this crate holds is over text
/// bounded by the input limit, so the conversions are exact.
fn shift(range: TextRange, offset: isize) -> TextRange {
    let start = usize::from(range.start());
    let len = usize::from(range.len());
    let moved = isize::try_from(start).expect("a range start fits in isize") + offset;
    let moved = usize::try_from(moved).expect("a moved range start stays a usize offset");
    TextRange::new(
        TextPosition::from(u32::try_from(moved).expect("a moved range start is a text size")),
        TextPosition::from(u32::try_from(moved + len).expect("a moved range end is a text size")),
    )
}

/// Move a destructuring binding and every range it carries.
fn translate_binding(binding: &mut Binding, offset: isize) {
    binding.range = shift(binding.range, offset);
    binding.name_range = binding.name_range.map(|range| shift(range, offset));
}
