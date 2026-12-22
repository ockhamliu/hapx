//! Internal diagnostic type and the finalization pipeline.
//!
//! Diagnostic stages (design §13): lexical → syntax → declaration/binder →
//! import/resolution → type → ArkTS restrictions → ArkUI/component. The stages
//! and the `FileId`-keyed entry that runs them live in
//! [`crate::analysis::check`]; this module owns the diagnostic *values*, their
//! codes, [`finalize`], and the byte ranges every stage speaks.
//!
//! # Protocol note
//!
//! This module is `lsp_types`-free: the byte range → UTF-16 LSP range
//! projection and the `Severity → lsp_types::DiagnosticSeverity` conversion
//! live at the adapter edge, in `features::lsp_projection`
//! (`R2-FEATURES-LSP-PROJECTION`), where the architecture keeps protocol
//! types. `tests/architecture/layer_guard.rs` pins the boundary for this whole layer.

use crate::text::TextRange;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Error,
    Warning,
    Information,
    Hint,
}

/// Stable diagnostic codes, grouped by stage with reserved ranges:
///
/// * 1xxx lexical
/// * 2xxx syntax
/// * 3xxx project/declaration/binder
/// * 4xxx import/module resolution
/// * 5xxx type
/// * 6xxx ArkTS language restrictions
/// * 7xxx ArkUI/component
///
/// The 1xxx block is reconciled with TypeScript reference codes captured in
/// the committed DevEco baseline (`tests/reference/syntax/syntax_baseline.json`,
/// gap plan §5.2/§7.5); conditions DevEco does not report keep Rust-specific
/// numbers inside the same block:
///
/// | Variant                          | Number | Reference message                              |
/// |----------------------------------|--------|------------------------------------------------|
/// | `LexInvalidCharacter`            | 1127   | "Invalid character."                           |
/// | `LexUnterminatedString`          | 1002   | "Unterminated string literal."                 |
/// | `LexInvalidNumber`               | 1004   | Rust-specific (no DevEco case)                 |
/// | `LexCommaExpected`               | 1005   | "',' expected."                                |
/// | `LexUnterminatedComment`         | 1010   | "'*/' expected."                               |
/// | `LexDigitExpected`               | 1124   | "Digit expected."                              |
/// | `LexHexDigitExpected`            | 1125   | "Hexadecimal digit expected."                  |
/// | `LexUnicodeEscapeInvalid`        | 1127   | "Invalid character."                           |
/// | `LexIdentifierExpected`          | 1003   | "Identifier expected."                         |
/// | `LexUnterminatedTemplate`        | 1160   | "Unterminated template literal."               |
/// | `LexBinaryDigitExpected`         | 1177   | "Binary digit expected."                       |
/// | `LexOctalDigitExpected`          | 1178   | "Octal digit expected."                        |
/// | `LexUnicodeEscapeValueOutOfRange`| 1198   | "An extended Unicode escape value must be between 0x0 and 0x10FFFF inclusive." |
/// | `LexUnterminatedUnicodeEscape`   | 1199   | "Unterminated Unicode escape sequence."        |
/// | `LexBigIntExponentialNotation`   | 1352   | "A bigint literal cannot use exponential notation." |
/// | `LexBigIntMustBeInteger`         | 1353   | "A bigint literal must be an integer."         |
/// | `LexNumericSeparatorNotAllowed`  | 6188   | "Numeric separators are not allowed here."     |
/// | `LexConsecutiveNumericSeparators`| 6189   | "Multiple consecutive numeric separators are not permitted." |
///
/// 6188/6189 are TypeScript *syntax* codes that live above 6000 in the
/// TypeScript table; they are declared inside the lexer block because the
/// block collects all lexer-produced codes and is ordered by the TypeScript
/// reference number, not by the stage ranges of the Rust-specific codes.
/// The reconciliation renumbered the two lexical variants that previously
/// mirrored a placeholder 1xxx sequence (template 1003 → 1160, comment
/// 1005 → 1010) and converged the non-backslash illegal-character report
/// from its Rust-specific 1001 to the oracle's 1127 (gap plan §7.8);
/// otherwise existing variants keep their numbers.
/// Do not renumber existing variants going forward; add a variant instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticCode {
    // Lexical (1xxx) — TS reference codes, ordered by number; Rust-specific
    // conditions keep their historical numbers (see the table above).
    LexInvalidCharacter,
    LexUnterminatedString,
    LexInvalidNumber,
    LexCommaExpected,
    LexUnterminatedComment,
    LexDigitExpected,
    LexHexDigitExpected,
    LexUnicodeEscapeInvalid,
    LexUnterminatedTemplate,
    LexBinaryDigitExpected,
    LexOctalDigitExpected,
    LexUnicodeEscapeValueOutOfRange,
    LexUnterminatedUnicodeEscape,
    LexBigIntExponentialNotation,
    LexBigIntMustBeInteger,
    LexNumericSeparatorNotAllowed,
    LexConsecutiveNumericSeparators,
    // Syntax (2xxx).
    SyntaxUnexpectedToken,
    SyntaxUnexpectedEof,
    /// "Nesting is too deep." (Rust-specific, 2008): the input nests past the
    /// parser's recursion budget (`arkts_lsp::syntax::parser`'s
    /// `MAX_PARSE_DEPTH`); anchored on the token where the refused production
    /// would have started, with the over-deep construct consumed as an error
    /// node so the enclosing structure still closes normally.
    ///
    /// The reference has no equivalent: the customized TypeScript 4.9.5 in
    /// DevEco parses 1000 nested blocks/`while`s with zero diagnostics and
    /// then dies with a JavaScript `RangeError: Maximum call stack size
    /// exceeded` (2000 nested blocks, 5000 nested parens), so this code sits
    /// beside the other Rust-specific 2001–2007 syntax codes instead of
    /// mirroring a TypeScript number.
    SyntaxNestingTooDeep,
    SyntaxMissingSemicolon,
    SyntaxMissingBrace,
    SyntaxMissingParen,
    SyntaxMalformedImport,
    SyntaxMalformedExport,
    /// "Declaration or statement expected." (TS 1128): an `else` reached
    /// without a preceding `if` (orphan or duplicate); anchored on the
    /// keyword token (gap plan §7.1).
    SyntaxDeclarationExpected,
    /// "Identifier expected." (TS 1003): a member or declaration name was
    /// required but the current token cannot start one; anchored on the
    /// current token (gap plan §7 item 1, oracle probes `model?.`,
    /// `function (`).
    SyntaxIdentifierExpected,
    /// "Type expected." (TS 1110): a type annotation position reached a
    /// token that cannot start a type; anchored on the current token
    /// (baseline `type-missing-after-colon`, gap plan §7 item 1).
    SyntaxTypeExpected,
    /// "Expression or comma expected." (TS 1137): an array literal element
    /// position reached a token that cannot start an element; the list
    /// stops so the following statement stays a sibling (gap plan §7
    /// item 1).
    SyntaxExpressionOrCommaExpected,
    /// "'catch' or 'finally' expected." (TS 1472): a `try` block without a
    /// following handler; anchored on the first token after the try block
    /// (gap plan §7.1).
    SyntaxCatchFinallyExpected,
    /// "Variable declaration expected." (TS 1134): a declarator name
    /// position reached a token that cannot start a binding; anchored on
    /// the current token (baseline `decl-missing-variable-name`, gap plan
    /// §5.11).
    SyntaxVariableDeclarationExpected,
    /// "Expression expected." (TS 1109): a `...` spread token in a bare
    /// expression position; anchored on the `...` token (gap plan §7.8).
    SyntaxExpressionExpected,
    /// "Unexpected token. A constructor, method, accessor, or property was
    /// expected." (TS 1068): a class/struct body reached a token that cannot
    /// start a member; anchored on that token (DevEco probes
    /// `class A { x() {}, y() {} }`, `class A { , y }`, `class A { = 1 }`,
    /// `class A { {} }`, `class A { 1n }`).
    SyntaxClassMemberExpected,
    /// "Property or signature expected." (TS 1131): an interface body or a
    /// type literal reached a token that cannot start a type member;
    /// anchored on that token (DevEco probes `interface I { x {} }`,
    /// `interface I { x = 1 }`, `interface I { x! }`).
    SyntaxPropertyOrSignatureExpected,
    /// "An instantiation expression cannot be followed by a property access."
    /// (TS 1477): a bare instantiation expression reaches a `.` or a
    /// member-selecting `?.`; anchored on the `<…>` type-argument group
    /// (DevEco probes `a<b>.c;`, `obj.f<number>.c;`, `a<b>?.c;`,
    /// `f<T>.x = 1;`, and the non-reports `a<b>?.[0];`, `a<b>?.();`,
    /// `(a<b>).c;`).
    SyntaxInstantiationExpressionPropertyAccess,
    /// "'{' or ';' expected." (TS 1144): a function or method body that does
    /// not open where the reference requires it; anchored on the token that
    /// should have opened the body, with that token left for the enclosing
    /// production to re-parse (DevEco probe `class C { m(): this<T> {} }` →
    /// `1144[19,20)` + `1128[26,27)`). The reference reaches it through
    /// `parseFunctionBlockOrSemicolon`'s `or_expected` diagnostic, which is
    /// why it carries its own parser kind
    /// ([`crate::syntax::error::SyntaxErrorKind::BraceOrSemicolonExpected`])
    /// instead of the shared `MissingBrace`.
    ///
    /// [`DiagnosticCode::SyntaxMissingBrace`] keeps the Rust-specific 2004 for
    /// the missing-`{`/missing-`}` conditions the reference answers with TS 1005
    /// (unclosed type literal, mapped type, arrow/function body, class/struct
    /// body, and the bodies that end at a module-only declaration); those sites
    /// are unchanged by this entry.
    SyntaxBraceOrSemicolonExpected,
    // Static ETS (ArkTS 1.2) syntax. These have no standard TypeScript
    // diagnostic code, so the block keeps Rust-specific 2xxx numbers beside
    // [`DiagnosticCode::SyntaxNestingTooDeep`]; only the explicit static mode
    // can produce them.
    SyntaxEtsCharLiteralLength,
    SyntaxEtsPackageNotTopLevel,
    SyntaxEtsPackagePrefixed,
    SyntaxEtsEnumUnderlyingType,
    SyntaxEtsEnumMemberInitializerRequired,
    SyntaxEtsModifierNotAllowed,
    SyntaxEtsAnnotationWhitespace,
    SyntaxEtsAnnotationNotTopLevel,
    SyntaxEtsInvalidAnnotationValue,
    SyntaxEtsAnnotationArgumentInitializer,
    SyntaxEtsAnnotationSingleArgument,
    SyntaxEtsArrayDimensionRequired,
    // Declaration/binder (3xxx).
    ProjectMissingBuildProfile,
    ProjectMissingModule,
    ProjectMissingSourceRoot,
    ProjectInvalidManifest,
    DeclarationDuplicateName,
    /// "Duplicate identifier '{name}'." (TS 2300) for a **type-body** member:
    /// a duplicated property signature in an interface body or a type literal
    /// ([`crate::analysis::type_members`]). The reference anchors it on the
    /// name token of *every* member sharing the name and additionally reports
    /// [`DiagnosticCode::TypeSubsequentPropertyMismatch`] when the types
    /// differ.
    ///
    /// This carries the reference number while
    /// [`DiagnosticCode::DeclarationDuplicateName`] (3005) keeps its historical
    /// Rust-specific number for module/statement scopes and the class/struct
    /// member rule, which this batch leaves untouched (see
    /// [`crate::analysis::type_members`] for the probe record and the frozen
    /// class/struct path). Same precedent as the 6188/6189 lexical codes: a
    /// variant is declared in the block of the stage that produces it even
    /// when its number follows the TypeScript table.
    DeclarationDuplicateTypeMember,
    DeclarationMissingName,
    /// `'{name}' is declared but its value is never read.` (TS 6133) for an
    /// import binding nothing reads, as a **warning** anchored on the **local
    /// binding token** — never on the whole clause, and never on a sibling
    /// specifier that is used
    ///
    /// Like [`DiagnosticCode::DeclarationDuplicateTypeMember`] (2300) this
    /// carries the reference number even though the declaration/binder block
    /// is the 3xxx range: the block groups by the *stage that produces the
    /// report*, and unused-local reporting is the binder's declaration rule
    /// (the reference reaches it through the same checker pass that answers
    /// duplicate identifiers), not a resolution or type rule. The reference
    /// emits it under `noUnusedLocals` as a non-error report, and keeps the
    /// sentence body verbatim — the message ends `is declared but its value is
    /// never read.` with the binding's own local name.
    ///
    /// Extending the family to unused locals, parameters, private members and
    /// exports is deliberately **not** part of this rule (
    /// non-goals): those need declaration-kind-specific reachability the
    /// binder's identity alone does not answer.
    DeclarationUnusedImport,
    DeclarationUnusedParameter,
    DeclarationUnusedMember,
    DeclarationUnusedLocal,
    // Resolution (4xxx).
    ResolutionModuleNotFound,
    ResolutionFileNotFound,
    ResolutionAmbiguousModule,
    /// An installed package the importing module does not declare (issue
    /// navigation still explains it, but the import itself is illegal.
    ResolutionUndeclaredDependency,
    /// A declared package with no installed entity: an explicit miss, never a
    /// fabricated symbol.
    ResolutionDependencyNotInstalled,
    /// A package directory was found but its declared entry cannot be
    /// established (`types`/`main` escape, corrupt manifest, missing file), so
    /// the import cannot be navigated (; the review's
    /// found-but-entryless finding, now its own code).
    ResolutionPackageEntryUnusable,
    /// `Module '"<specifier>"' has no exported member '<name>'.` (TS 2305
    /// semantics, Rust-specific code 4007, ): a **named** import or
    /// named re-export that asks a resolvable local relative module for an
    /// exported name the module's export table provably does not publish.
    ///
    /// The verdict is [`crate::analysis::module_graph::ModuleGraph`]'s
    /// three-way export-presence query (`Published` / `ProvenAbsent` /
    /// `Unproven`): only `ProvenAbsent` reports. A module the resolver cannot
    /// load, a target with lexical or syntax errors, an `export *` branch that
    /// does not resolve, a re-export chain that hits its cycle/depth/work
    /// bound, and a relative specifier that resolves to more than one existing
    /// candidate all answer `Unproven`, so an unproven surface never invents a
    /// missing member. A missing **module** keeps the resolution family's
    /// `ResolutionFileNotFound` (4002) for a relative specifier and
    /// `ResolutionModuleNotFound` (4001) for a bare one; this variant is only
    /// for a module that resolved.
    ///
    /// The rule lives in [`crate::analysis::missing_exports`] and runs in the
    /// shared check pipeline's resolution stage
    /// ([`crate::analysis::check::diagnostics`]), so the LSP publication edge
    /// and `hapx check` consume one report. It is anchored on the imported
    /// name token (the `ImportSpecifier`), not on the whole clause and not on
    /// the module string; the message keeps TS's spelling with the specifier's
    /// source quotes reproduced inside single quotes.
    ///
    /// Out of scope by the same rule order: a missing **default** export
    /// (TS 1192, a different code and anchor), namespace imports (they name
    /// the module, never a member), non-relative package/SDK imports (HAR/HSP
    /// member surfaces are a separate follow-up), and JSON/resources (not
    /// ArkTS modules).
    ResolutionMissingNamedExport,
    // Type (5xxx) — the type checker's diagnostics. A variant produced by the
    // type core keeps its reference number rather than a 5xxx placeholder.
    /// "Subsequent property declarations must have the same type.  Property
    /// '{name}' must be of type '{first}', but here has type '{here}'."
    /// (TS 2717), anchored on the later declaration's name token
    /// ([`crate::analysis::type_members`]). The message repeats the two spaces
    /// after the sentence period exactly as the reference renders it.
    TypeSubsequentPropertyMismatch,
    // Static ETS type checks. They are declared in this block because the
    // type stage produces them even though 2083/2084/2178 fall numerically
    // inside the syntax range.
    /// `Type 'x' cannot be assigned to type 'y'` (`2318`): a static ETS
    /// annotated declaration or assignment whose constant/literal value does
    /// not fit the target's primitive or literal type. Anchored on the **value
    /// expression** (`let n: int = 1.5` reports at `1.5`, not at `n`).
    StaticEtsTypeNotAssignable,
    /// `Cannot inherit with 'final' modifier.` (`2178`): a class whose local
    /// superclass declaration is `final`. Anchored on the superclass name.
    StaticEtsExtendingFinal,
    /// `Native, Abstract and Declare methods cannot have body.` (`2083`): a
    /// native function/method with a body. Anchored on the body's opening
    /// brace.
    StaticEtsNativeFunctionBody,
    /// `Native constructor declaration cannot have a body.` (`2084`): a native
    /// constructor with a body. Anchored on the body's opening brace.
    StaticEtsNativeConstructorBody,
    // Type checking (P4.4b). Each variant carries its TypeScript checker
    // number, like the syntax block above (the pipeline's stage ordering is
    // what groups them, not the number's leading digit).
    /// `Type 'x' is not assignable to type 'y'.` (TS 2322): an annotated
    /// initializer, a `return` operand, an arrow expression body, an array
    /// literal element, or an object literal's excess property.
    TypeNotAssignable,
    /// `Argument of type 'x' is not assignable to parameter of type 'y'.`
    /// (TS 2345): a call argument against its parameter type.
    TypeArgumentNotAssignable,
    /// `Value of type 'typeof A' is not callable. Did you mean to include
    /// 'new'?` (TS 2348): a **call** whose callee is a **class value** — the
    /// constructor object itself, which the reference answers with the "did you
    /// mean `new`" spelling instead of the 2349 family. An ArkUI
    /// `struct` value written as its declaration name is **not** this code: its
    /// call is component construction. Anchored
    /// on the callee expression, like 2349, and the verdict is
    /// [`crate::analysis::ty::CallTargetVerdict::ValueNotCallable`]'s.
    TypeValueNotCallable,
    /// `This expression is not callable.` (TS 2349): a **call** whose callee's
    /// type provably carries no call signature. Anchored on the
    /// callee expression itself, parentheses included, which is the
    /// reference's anchor (`const n = 1; n();` reports 2349 at `n`;
    /// `(n)()` at `(n)`). The verdict is
    /// [`crate::analysis::ty::CallTargetVerdict::NotCallable`]'s — the shared
    /// inference query's, never a selector of this layer's — and the message's
    /// second line names the **apparent** type the reference prints
    /// (`Number`, `String`, `{}`): see
    /// [`crate::analysis::ty::diagnostics`].
    TypeNotCallable,
    /// `This expression is not constructable.` (TS 2351): a **`new`** whose
    /// callee's type provably carries no construct signature.
    /// Anchored on the callee expression, parentheses included
    /// (`new (n)()` reports at `(n)`). A function-typed callee is deliberately
    /// *not* this code: the reference reports its TS 7009 (implicit `any`)
    /// there, so the shared verdict stays indeterminate and this stage stays
    /// silent.
    TypeNotConstructable,
    /// `Expected N arguments, but got M.` (TS 2554): call arity. When the
    /// signature admits a range, `N` is the reference's `min-max` spelling,
    /// which is the same code with a wider first placeholder.
    TypeArgumentCount,
    /// `Expected at least N arguments, but got M.` (TS 2555): call arity for
    /// a signature with a rest parameter, whose upper bound is unbounded.
    TypeArgumentCountAtLeast,
    /// `Expected N type arguments, but got M.` (TS 2558): a call's explicit
    /// type-argument list whose length disagrees with the callee's declared
    /// type-parameter count.
    TypeTypeArgumentCount,
    /// `Type 'x' does not satisfy the constraint 'y'.` (TS 2344): an explicit
    /// call-position type argument that violates the declared `extends`
    /// clause of the parameter it binds.
    TypeArgumentConstraint,
    /// `No overload matches this call.` (TS 2769): a **multi-candidate**
    /// overload group (a same-scope `function` group, a class method group or
    /// a class constructor group) whose every candidate accepts the arity and
    /// whose argument relations reject, so the reference prints one
    /// `Overload N of M, '<signature>', gave the following error.` line per
    /// candidate instead of a single TS 2345.
    ///
    /// Anchored on the argument every candidate rejects in common — the
    /// reference's own span, taken from the first applicability diagnostic it
    /// keeps — and on the whole call/`new` expression when the candidates
    /// reject different arguments. A group the model cannot decide
    /// (`ambiguous`, an undecidable relation, an exhausted budget) stays
    /// silent: 2769 claims a proof this stage must have.
    TypeNoOverloadMatches,
    /// `Conversion of type 'x' to type 'y' may be a mistake because neither
    /// type sufficiently overlaps with the other.` (DevEco 2846): an `as`
    /// assertion whose target type and (literal-widened) operand type are not
    /// related in either direction. Anchored on the **whole assertion
    /// expression**, which is the reference's anchor — the committed baseline
    /// records `2846@39..50` on `v as number` (`flow-cast-mistake`) and the
    /// same code on `v as boolean` (`flow-cast-unrelated`).
    ///
    /// The reference's message is TS 2352's head sentence, printed **without**
    /// TS's trailing `If this was intentional, convert the expression to
    /// 'unknown' first.` and with the relation's elaboration line kept, which
    /// the baseline's two cases pin byte for byte. The rule and its
    /// fail-closed boundary live in
    /// [`crate::analysis::ty::diagnostics`].
    TypeAssertionMistake,
    /// `Property 'y' is missing in type 'x' but required in type 'z'.`
    /// (TS 2741): one required property absent from an object literal against
    /// an inline object type.
    TypeMissingProperty,
    /// `Type 'x' is missing the following properties from type 'z': a, b`
    /// (TS 2739): two to five required properties absent.
    TypeMissingProperties,
    /// `Type 'x' is missing the following properties from type 'z': a, b, c,
    /// d, and N more.` (TS 2740): six or more required properties absent.
    TypeMissingManyProperties,
    /// `The left-hand side of an assignment expression must be a variable or a
    /// property access.` (TS 2364): an assignment whose target expression is a
    /// shape that can never name a location to write — a literal, a call, a
    /// `new` expression, a conditional, a template, an arrow/function
    /// expression, or bare `this`. Anchored on the whole target expression
    /// (its parentheses included), which is where the reference anchors it
    /// (probe evidence in [`crate::analysis::ty::diagnostics`]).
    TypeInvalidAssignmentTarget,
    /// `'X' only refers to a type, but is being used as a value here.`
    /// (TS 2693): a **value** occurrence of a name an import clause bound as
    /// type-only — a `type`-modified clause (`import type X from …`,
    /// `import type { X } from …`) or an inline-`type` element
    /// (`import { type X } from …`). The binding's own space
    /// ([`crate::analysis::item_tree::ImportBinding::space`]) is the single
    /// source of the rule; the value half of inference already refuses to
    /// answer a value for such a name, and this is the report that tells the
    /// user why. Anchored on the whole value-position expression.
    TypeOnlyValueUse,
    /// `Cannot use namespace 'X' as a value.` (TS 1361): the same rule for a
    /// `type`-modified **namespace** import (`import type * as ns from …`),
    /// whose reference code is 1361 rather than 2693. Anchored on the whole
    /// value-position expression.
    TypeOnlyNamespaceValueUse,
    /// `Function lacks ending return statement and return type does not include
    /// 'undefined'.` (TS 2366): a callable with an explicit return annotation
    /// that does not admit `undefined` and a block body that can certainly
    /// reach its end. Anchored on the return type annotation, which is the
    /// reference's own anchor. The fall-through is proven by
    /// [`crate::analysis::flow::falls_through`]; a shape that analysis cannot
    /// read stays silent rather than accusing a callable that always returns.
    TypeFunctionLacksEndingReturn,
    /// `A function returning 'never' cannot have a reachable end point.`
    /// (TS 2534): a callable whose **written** return annotation is `never` and
    /// whose block body can certainly reach its end. Anchored on the return type
    /// annotation, which is the reference's own anchor for this family.
    ///
    /// The rule shares [`crate::analysis::flow::falls_through`] with the rest of
    /// the missing-return family, so a body whose end is proven unreachable (all
    /// paths throw, a modeled infinite loop, a `never`-returning call tail) stays
    /// silent; the `never` annotation is what picks this code over TS 2355/TS
    /// 2366, which never fire on the same callable. A generator callable is never
    /// accused: its effective return type is its `Generator`/`AsyncGenerator`,
    /// so the reference answers its `never` annotation with TS 2322.
    TypeFunctionNeverHasReachableEnd,
    TypeFunctionMustReturnValue,
    /// `Variable 'x' is used before being assigned.` (TS 2454): a **read** of a
    /// local binding that some reachable path reaches without assigning it,
    /// where the declaration's own type admits neither `undefined` nor
    /// `any`/`unknown`/`void`. Anchored on the read expression,
    /// which is the reference's own anchor; the declaration the read resolves
    /// to decides the gate and its own exemptions (`let x!: T`, `declare`).
    ///
    /// The flow fact behind it is `analysis::infer`'s definite-assignment walk
    /// — a must-analysis over the same bodies the type stage already infers —
    /// and a shape that walk cannot prove stays silent rather than accusing a
    /// read that may well be assigned.
    TypeVariableUsedBeforeAssigned,
    /// `Namespace 'X' has no exported member 'Y'.` (TS 2694): a **qualified
    /// type name** (`window.abstract`) whose container provably declares no
    /// member of that name. Anchored on the missing segment's own token, which
    /// is the reference's anchor (DevEco 26.0.0.851 / TS 4.9.5 strict probe:
    /// `window.abstract` reports `2694` on `abstract`).
    ///
    /// The rule and its conservative boundaries live in
    /// [`crate::analysis::ty::diagnostics`]. Its container is a local
    /// namespace/enum of the checked file or the declaration an import binding
    /// resolves to, and only a container whose member set is provably complete
    /// may report. A member that exists in **any** declaration space is never
    /// reported: a value-only member in a type position is the reference's
    /// TS 2749/2702 family, and it stays silent here rather than being
    /// mis-coded.
    TypeNamespaceMemberMissing,
    /// `Cannot find name '{name}'.` (TS 2304): a **value**-namespace occurrence
    /// of a name that resolution proves nothing binds.
    ///
    /// The verdict is the single source ([`crate::analysis::scope::resolve_name`],
    /// owned by the binder layer and shared with no text heuristic); the report
    /// is assembled by [`crate::analysis::unresolved_names`] and run by the
    /// shared check pipeline ([`crate::analysis::check`]) under
    /// [`CheckProfile::Full`](crate::analysis::check::CheckProfile::Full), so the
    /// LSP publication edge (`internal_diagnostics` / `document_diagnostics`) and
    /// `hapx check` consume the **same** report; the edge no longer appends a
    /// copy of its own. Narrower profiles (`semantic`,
    /// `syntax`) do not carry it, because name resolution needs the ambient and
    /// module surfaces the `Full` prefix observed. The committed
    /// type oracle does not run a `Full` pipeline check, so its three 2304
    /// reference observations stay registered false negatives; the coverage
    /// boundary and its reason are in `docs/arkts-lsp.md`.
    ///
    /// Anchored on the occurrence's own name token, exactly as the reference
    /// anchors it, and every shape resolution cannot prove complete
    /// (`enum`/`namespace` bodies, `with`, recovery regions, script-shaped
    /// documents, an unobserved or truncated SDK ambient surface, …) fails
    /// closed: no report rather than an unproven one.
    CannotFindName,
    /// `Property 'Y' does not exist on type 'X'.` (TS 2339): a **member
    /// access** whose receiver's member set is provably complete and does not
    /// carry the name. Anchored on the member's own name token, which is the
    /// reference's anchor (DevEco 26.0.0.851 / TS 4.9.5 strict probe, compiler
    /// `a5edb97f…` — the same blessed compiler as
    /// `tests/reference/types/type_baseline.json`):
    ///
    /// ```text
    /// const o = { a: 1 }; o.b;          2339 [22,23) "b"
    ///     Property 'b' does not exist on type '{ a: number; }'.
    /// const o = { a: 1 }; o?.b;         2339 [23,24) "b"   (optional access
    ///                                                        reports the same)
    /// const o = { a: { b: 1 } }; o.a.c; 2339 [31,32) "c"
    ///     Property 'c' does not exist on type '{ b: number; }'.
    /// ```
    ///
    /// The verdict — and every shape that deliberately stays silent — lives in
    /// [`crate::analysis::member_lookup`], which the checker and inference both
    /// read, so no feature can call a member present while this reports it
    /// absent. Not the reference's answer for these, and silent here:
    /// `o['b']` (TS 7053, a different message and anchor), a name of type
    /// `any` (silent), and a name of type `unknown` (TS 18046).
    TypePropertyDoesNotExist,
    /// `'{name}' is possibly 'null'.` (TS 18047): a member access whose
    /// receiver is an **entity name** ([`isEntityNameExpression`]) whose
    /// narrowed type admits `null` and not `undefined`.
    ///
    /// The reference's own split, probed against the pinned compiler
    /// (DevEco 26.0.0.821 / TS 4.9.5, the `tests/reference/types/type_baseline.json`
    /// identity): an entity-name receiver prints its own source text and takes
    /// 18047/18048/18049 by which nullish member the type admits, while every
    /// other receiver shape takes the `Object is possibly …` 2531/2532/2533
    /// form instead. Anchored on the **receiver**, not on the member name:
    /// `function f(v: string | null) { return v.length; }` reports 18047 at
    /// `[46,47)` — the `v` — with the message `'v' is possibly 'null'.`.
    TypePossiblyNull,
    /// `'{name}' is possibly 'undefined'.` (TS 18048): the same rule with
    /// `undefined` alone — `function f(v?: string) { return v.length; }`
    /// reports 18048 at the receiver `v` (`[40,41)`), and a member-path
    /// receiver prints its whole path (`'b.v' is possibly 'undefined'.`).
    TypePossiblyUndefined,
    /// `'{name}' is possibly 'null' or 'undefined'.` (TS 18049): the receiver's
    /// type admits both, which the reference reports as one record rather than
    /// two.
    TypePossiblyNullOrUndefined,
    /// The resolved SDK declaration is marked `@deprecated` at the selected
    /// compile level. The reference anchors the member/name token and emits an
    /// informational `tsCheck` 6387 message.
    SdkDeprecated,
    // ArkTS restrictions (6xxx).
    RestrictionExplicitAny,
    RestrictionUnknownType,
    RestrictionDynamicImport,
    /// An object literal with no explicit class/interface context
    /// Owned by
    /// [`crate::analysis::untyped_object_literals`], which fails closed on
    /// every context the file's own declaration surface cannot prove.
    RestrictionUntypedObjectLiteral,
    // ArkUI/component (7xxx).
    /// A `struct` without a `build` method, whatever decorators it carries
    /// (reference `etsLint` id `requireBuildFunction`), anchored on the
    /// struct name.
    ArkUiStructMissingBuild,
    ArkUiBuilderMissingBody,
    /// A `struct` carrying none of `@Component`, `@ComponentV2`, or
    /// `@CustomDialog` (reference `etsLint` id `mainStructMissingDecorators`),
    /// anchored on the struct name.
    ///
    /// The reference reports this rule with `severity: 2` (Warning), unlike
    /// the other ArkUI rules (gap plan §9.16 and the N7 follow-up probe, both
    /// DevEco 26.0.0.821 `standardIndex` LSP sessions with
    /// `source: "etsLint"`; recorded in the `stages::arkui_diagnostics` probe
    /// block and locked by
    /// `entry_without_component_is_a_warning_and_the_other_rules_stay_errors`).
    /// The historical severity and its `@Entry`-only trigger were aligned with
    /// the reference surface.
    ArkUiMainStructMissingDecorators,
    ArkUiBuildNotFirstField,
    /// The `@Entry`/`@Component` decorator on a `class`/function/method/field
    /// (reference `etsLint` id `decoratorsSupportedOnStructOnly`).
    ArkUiDecoratorOnNonStruct,
    /// More than one `@Entry` decorator in one file (reference `etsLint` id
    /// `duplicateEntry`).
    ArkUiDuplicateEntry,
    /// A `struct` with more than one `build()` method (reference `etsLint` id
    /// `duplicateBuild`).
    ArkUiDuplicateBuild,
    /// A `@Styles` function or method with formal parameters (reference
    /// `etsLint` id `invalidStylesDecorator`).
    ArkUiStylesWithParameters,
    /// `@Extend`/`@AnimatableExtend` written in a member position rather than
    /// global scope (reference `etsLint` id `invalidExtendDecorator`).
    ArkUiExtendOutsideGlobalScope,
    /// A written `@Extend(...)`/`@AnimatableExtend(...)` argument list that
    /// does not carry exactly one component argument (reference `etsLint` id
    /// `multipleComponentsDecorated`).
    ArkUiExtendArgumentCount,
    /// A `struct` carrying none of the struct decorators the reference
    /// accepts, under an SDK whose API level is at least 12 (reference
    /// `etsLint` id `structMissingDecoratorAPI12`).
    ArkUiStructMissingDecorator,
    /// A `build()` method of a `struct` with formal parameters (reference
    /// `etsLint` id `noParamsForBuildFunction`); one diagnostic per
    /// parameter.
    ArkUiBuildWithParameters,
    /// A struct-level decorator outside the SDK API level's accept list
    /// (reference `etsLint` id `structNoCustomDecorator`), reported with
    /// `severity: 2` (Warning) once per decorator, anchored on the decorator
    /// (argument list included).
    ArkUiStructNoCustomDecorator,
    /// A `struct` carrying none of `@Entry`, `@Component`, `@ComponentV2`,
    /// `@Preview`, `@CustomDialog`, or `@Reusable` below SDK API 12
    /// (reference `etsLint` id `structMissingDecorator`, the pre-API-12
    /// branch of [`DiagnosticCode::ArkUiStructMissingDecorator`]).
    ArkUiStructMissingDecoratorPreApi12,
    /// `@ReusableV2` on a `struct` that is not also `@ComponentV2` (reference
    /// `etsLint` id `noComponentV2WithReusableV2`), anchored on the struct
    /// name.
    ArkUiReusableV2WithoutComponentV2,
    /// A bare `@CustomDialog` struct without a property whose declared type
    /// is `CustomDialogController` (reference `etsLint` id
    /// `dialogMissingController`), anchored on the struct name.
    ArkUiCustomDialogMissingController,
    /// A `List` component in a `build()`/`@Builder` body without both its
    /// width and height initialized (reference `etsLint` id
    /// `invalidInitOfList`, message
    /// "You are advised to initialize the width and height attributes of the
    /// List component."). Anchored on the `List` callee token, exactly like
    /// the reference rule; see [`crate::analysis::arkui_list_init`].
    ArkUiInvalidInitOfList,
    /// `entry-struct-no-export` on an exported struct's `@Entry` decorator.
    ArkUiEntryStructExported,
    /// A table-listed literal color on a `ResourceColor` ArkUI attribute.
    ArkUiColorConsistent,
    /// A table-listed `vp`/`px` literal on a bordered-size attribute.
    ArkUiVpAndPxSize,
    /// A table-listed `vp` literal on `padding`.
    ArkUiVpSize,
    /// A non-UI expression statement in a `build`/`@Builder` body.
    ArkUiNoNonUISyntax,
    /// `@Prop`/`@Link`/`@ObjectLink` on an `@Entry` component field.
    ArkUiDisallowDecoratorInEntry,
    /// A `@State` field whose type is `any`.
    ArkUiPropertyTypeNoAny,
    // API applicability (8xxx). These are **not** TypeScript reference codes:
    // they report a declaration this project's own SDK selection cannot use,
    // a question the pure in-file type checker does not ask.
    /// The selected `compileSdkVersion` does not contain the declaration: it
    /// does not exist in the SDK being compiled.
    ApplicabilityCompileExcluded,
    /// The declaration starts above `compatibleSdkVersion`; the severity is
    /// the project's `strictMode.apiCompatibilityCheck` value (warn/error).
    ApplicabilityCompatibility,
    /// At least one selected device does not support the declaration.
    ApplicabilityDevice,
    /// The declaration is outside the atomic-service API set the project's
    /// bundle type selects.
    ApplicabilityAtomicService,
    /// DevEco's `canIUse` warning for a `@syscap` present on some selected
    /// devices and absent on others.
    ApplicabilityCanIUse,
    /// An SDK API requires a permission that the application's entry module
    /// does not request (reference `tsCheck` id 28079).
    PermissionNotDeclared,
    /// A call to an SDK declaration whose structured `@throws` metadata is not
    /// protected by an enclosing `catch`, anchored on the callee name
    /// (reference `etsLint` id `addTryCatch`).
    SdkExceptionUnhandled,
    /// A call to an SDK declaration whose structured `@throws` metadata is not
    /// protected and whose **matched overload** hands out a promise wrapper,
    /// anchored on the callee name (reference `etsLint` id `addAsyncCatch`).
    /// The reference separates the two: a synchronous throw is handled by a
    /// `try`/`catch` statement, an asynchronous rejection by a `.catch(…)`
    /// continuation on the call.
    SdkAsyncExceptionUnhandled,
}

impl DiagnosticCode {
    pub fn number(&self) -> u32 {
        match self {
            DiagnosticCode::LexInvalidCharacter => 1127,
            DiagnosticCode::LexUnterminatedString => 1002,
            DiagnosticCode::LexInvalidNumber => 1004,
            DiagnosticCode::LexCommaExpected => 1005,
            DiagnosticCode::LexUnterminatedComment => 1010,
            DiagnosticCode::LexDigitExpected => 1124,
            DiagnosticCode::LexHexDigitExpected => 1125,
            DiagnosticCode::LexUnicodeEscapeInvalid => 1127,
            DiagnosticCode::LexUnterminatedTemplate => 1160,
            DiagnosticCode::LexBinaryDigitExpected => 1177,
            DiagnosticCode::LexOctalDigitExpected => 1178,
            DiagnosticCode::LexUnicodeEscapeValueOutOfRange => 1198,
            DiagnosticCode::LexUnterminatedUnicodeEscape => 1199,
            DiagnosticCode::LexBigIntExponentialNotation => 1352,
            DiagnosticCode::LexBigIntMustBeInteger => 1353,
            DiagnosticCode::LexNumericSeparatorNotAllowed => 6188,
            DiagnosticCode::LexConsecutiveNumericSeparators => 6189,
            DiagnosticCode::SyntaxUnexpectedToken => 2001,
            DiagnosticCode::SyntaxUnexpectedEof => 2002,
            DiagnosticCode::SyntaxNestingTooDeep => 2008,
            DiagnosticCode::SyntaxMissingSemicolon => 2003,
            DiagnosticCode::SyntaxMissingBrace => 2004,
            DiagnosticCode::SyntaxMissingParen => 2005,
            DiagnosticCode::SyntaxMalformedImport => 2006,
            DiagnosticCode::SyntaxMalformedExport => 2007,
            DiagnosticCode::SyntaxDeclarationExpected => 1128,
            DiagnosticCode::SyntaxIdentifierExpected => 1003,
            DiagnosticCode::SyntaxTypeExpected => 1110,
            DiagnosticCode::SyntaxExpressionOrCommaExpected => 1137,
            DiagnosticCode::SyntaxVariableDeclarationExpected => 1134,
            DiagnosticCode::SyntaxCatchFinallyExpected => 1472,
            DiagnosticCode::SyntaxExpressionExpected => 1109,
            DiagnosticCode::SyntaxClassMemberExpected => 1068,
            DiagnosticCode::SyntaxPropertyOrSignatureExpected => 1131,
            DiagnosticCode::SyntaxInstantiationExpressionPropertyAccess => 1477,
            DiagnosticCode::SyntaxBraceOrSemicolonExpected => 1144,
            DiagnosticCode::SyntaxEtsCharLiteralLength => 2009,
            DiagnosticCode::SyntaxEtsPackageNotTopLevel => 2010,
            DiagnosticCode::SyntaxEtsPackagePrefixed => 2014,
            DiagnosticCode::SyntaxEtsEnumUnderlyingType => 2011,
            DiagnosticCode::SyntaxEtsEnumMemberInitializerRequired => 2012,
            DiagnosticCode::SyntaxEtsModifierNotAllowed => 2013,
            DiagnosticCode::SyntaxEtsAnnotationWhitespace => 2015,
            DiagnosticCode::SyntaxEtsAnnotationNotTopLevel => 2016,
            DiagnosticCode::SyntaxEtsInvalidAnnotationValue => 2017,
            DiagnosticCode::SyntaxEtsAnnotationArgumentInitializer => 2018,
            DiagnosticCode::SyntaxEtsAnnotationSingleArgument => 2019,
            DiagnosticCode::SyntaxEtsArrayDimensionRequired => 2020,
            DiagnosticCode::ProjectMissingBuildProfile => 3001,
            DiagnosticCode::ProjectMissingModule => 3002,
            DiagnosticCode::ProjectMissingSourceRoot => 3003,
            DiagnosticCode::ProjectInvalidManifest => 3004,
            DiagnosticCode::DeclarationDuplicateName => 3005,
            DiagnosticCode::DeclarationDuplicateTypeMember => 2300,
            DiagnosticCode::DeclarationMissingName => 3006,
            DiagnosticCode::DeclarationUnusedImport
            | DiagnosticCode::DeclarationUnusedParameter
            | DiagnosticCode::DeclarationUnusedMember
            | DiagnosticCode::DeclarationUnusedLocal => 6133,
            DiagnosticCode::ResolutionModuleNotFound => 4001,
            DiagnosticCode::ResolutionFileNotFound => 4002,
            DiagnosticCode::ResolutionAmbiguousModule => 4003,
            DiagnosticCode::ResolutionUndeclaredDependency => 4004,
            DiagnosticCode::ResolutionDependencyNotInstalled => 4005,
            DiagnosticCode::ResolutionPackageEntryUnusable => 4006,
            DiagnosticCode::ResolutionMissingNamedExport => 4007,
            DiagnosticCode::TypeSubsequentPropertyMismatch => 2717,
            DiagnosticCode::StaticEtsTypeNotAssignable => 2318,
            DiagnosticCode::StaticEtsExtendingFinal => 2178,
            DiagnosticCode::StaticEtsNativeFunctionBody => 2083,
            DiagnosticCode::StaticEtsNativeConstructorBody => 2084,
            DiagnosticCode::TypeNotAssignable => 2322,
            DiagnosticCode::TypeArgumentNotAssignable => 2345,
            DiagnosticCode::TypeNotCallable => 2349,
            DiagnosticCode::TypeValueNotCallable => 2348,
            DiagnosticCode::TypeNotConstructable => 2351,
            DiagnosticCode::TypeArgumentCount => 2554,
            DiagnosticCode::TypeArgumentCountAtLeast => 2555,
            DiagnosticCode::TypeTypeArgumentCount => 2558,
            DiagnosticCode::TypeArgumentConstraint => 2344,
            DiagnosticCode::TypeNoOverloadMatches => 2769,
            DiagnosticCode::TypeAssertionMistake => 2846,
            DiagnosticCode::TypeMissingProperty => 2741,
            DiagnosticCode::TypeMissingProperties => 2739,
            DiagnosticCode::TypeMissingManyProperties => 2740,
            DiagnosticCode::TypeInvalidAssignmentTarget => 2364,
            DiagnosticCode::TypeOnlyValueUse => 2693,
            DiagnosticCode::TypeOnlyNamespaceValueUse => 1361,
            DiagnosticCode::TypeFunctionLacksEndingReturn => 2366,
            DiagnosticCode::TypeFunctionNeverHasReachableEnd => 2534,
            DiagnosticCode::TypeFunctionMustReturnValue => 2355,
            DiagnosticCode::TypeVariableUsedBeforeAssigned => 2454,
            DiagnosticCode::TypeNamespaceMemberMissing => 2694,
            DiagnosticCode::CannotFindName => 2304,
            DiagnosticCode::TypePropertyDoesNotExist => 2339,
            DiagnosticCode::TypePossiblyNull => 18047,
            DiagnosticCode::TypePossiblyUndefined => 18048,
            DiagnosticCode::TypePossiblyNullOrUndefined => 18049,
            DiagnosticCode::SdkDeprecated => 6387,
            DiagnosticCode::RestrictionExplicitAny => 6001,
            DiagnosticCode::RestrictionUnknownType => 6002,
            DiagnosticCode::RestrictionDynamicImport => 6003,
            DiagnosticCode::RestrictionUntypedObjectLiteral => 6004,
            DiagnosticCode::ArkUiStructMissingBuild => 7001,
            DiagnosticCode::ArkUiBuilderMissingBody => 7002,
            DiagnosticCode::ArkUiMainStructMissingDecorators => 7003,
            DiagnosticCode::ArkUiBuildNotFirstField => 7004,
            DiagnosticCode::ArkUiDecoratorOnNonStruct => 7005,
            DiagnosticCode::ArkUiDuplicateEntry => 7006,
            DiagnosticCode::ArkUiDuplicateBuild => 7007,
            DiagnosticCode::ArkUiStylesWithParameters => 7008,
            DiagnosticCode::ArkUiExtendOutsideGlobalScope => 7009,
            DiagnosticCode::ArkUiExtendArgumentCount => 7010,
            DiagnosticCode::ArkUiStructMissingDecorator => 7011,
            DiagnosticCode::ArkUiBuildWithParameters => 7012,
            DiagnosticCode::ArkUiStructNoCustomDecorator => 7013,
            DiagnosticCode::ArkUiStructMissingDecoratorPreApi12 => 7014,
            DiagnosticCode::ArkUiReusableV2WithoutComponentV2 => 7015,
            DiagnosticCode::ArkUiCustomDialogMissingController => 7016,
            DiagnosticCode::ArkUiInvalidInitOfList => 7017,
            DiagnosticCode::ArkUiEntryStructExported => 7018,
            DiagnosticCode::ArkUiColorConsistent => 7019,
            DiagnosticCode::ArkUiVpAndPxSize => 7020,
            DiagnosticCode::ArkUiVpSize => 7021,
            DiagnosticCode::ArkUiNoNonUISyntax => 7022,
            DiagnosticCode::ArkUiDisallowDecoratorInEntry => 7023,
            DiagnosticCode::ArkUiPropertyTypeNoAny => 7024,
            DiagnosticCode::ApplicabilityCompileExcluded => 8001,
            DiagnosticCode::ApplicabilityCompatibility => 8002,
            DiagnosticCode::ApplicabilityDevice => 8003,
            DiagnosticCode::ApplicabilityAtomicService => 8004,
            DiagnosticCode::ApplicabilityCanIUse => 28057,
            DiagnosticCode::PermissionNotDeclared => 28079,
            DiagnosticCode::SdkExceptionUnhandled => 8005,
            DiagnosticCode::SdkAsyncExceptionUnhandled => 8006,
        }
    }
}

/// An internal diagnostic in byte range, before LSP conversion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub code: DiagnosticCode,
    pub severity: Severity,
    pub message: String,
    pub range: TextRange,
}

impl Diagnostic {
    pub fn new(
        code: DiagnosticCode,
        severity: Severity,
        range: TextRange,
        message: impl Into<String>,
    ) -> Diagnostic {
        Diagnostic {
            code,
            severity,
            message: message.into(),
            range,
        }
    }
}

/// Deduplicate (identical code+range+message) and stably sort: by start
/// offset, then end offset, then code, then message. Deterministic.
pub fn finalize(diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(diagnostics.len());
    for diag in diagnostics {
        if seen.insert((diag.code, diag.range, diag.message.clone())) {
            out.push(diag);
        }
    }
    out.sort_by(|a, b| {
        (a.range.start(), a.range.end(), a.code, &a.message).cmp(&(
            b.range.start(),
            b.range.end(),
            b.code,
            &b.message,
        ))
    });
    out
}
