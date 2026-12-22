//! Type diagnostics: design §13 stage 5, gap plan P4.4b.
//!
//! [`type_diagnostics`] turns the P4.4a assignability relation into
//! reference-aligned diagnostics for one parsed file. It consumes the
//! [`ParseOutput`] the caller already produced — it never parses — lowers it
//! with [`BodyMap::lower`], runs [`infer_def`] once per def, and then walks
//! each body once. A *body* is a declaration's body (a function body, a
//! declarator initializer) or the synthetic module body over the file's
//! remaining top-level statements (P4.4c), so a module-level `f('x');` is
//! checked where it is written. Nothing here reads the filesystem, the
//! environment, or the LSP layer; ranges stay byte ranges in the file (UTF-16
//! conversion happens in `features`, design §13).
//!
//! # Gating
//!
//! The stage is gated by the *caller* (`features::diagnostics`) to the ArkTS
//! and TypeScript language modes: JavaScript has no annotation syntax, so
//! every rule below would be dead weight there. The stage itself is a pure
//! function of the parse output, which keeps the pipeline order in
//! `features::diagnostics` unchanged for every other stage.
//!
//! # Reference alignment
//!
//! Codes, anchors and messages mirror the blessed checker baseline
//! (`crates/arkts/lsp/tests/reference/types/type_baseline.json`, DevEco 26.0.0.821 /
//! TS 4.9.5 strict). `tests/analysis/type_diagnostics.rs` pins an explicit allowlist
//! byte-for-byte; this table is the contract for everything else:
//!
//! | rule | code | anchor |
//! |------|------|--------|
//! | annotated initializer incompatible | 2322 | binding name (`const bad: boolean = 1` → `bad`) |
//! | `return expr` incompatible | 2322 | the whole `return` statement |
//! | arrow expression body incompatible | 2322 | the expression body |
//! | array/tuple literal element incompatible | 2322 | the element expression, target = the *element* type |
//! | excess property in an object literal | 2322 | the excess member (`y: 2`), plus the TS suffix (argument position: the reference's 2345 here — see below) |
//! | property type in an object literal | 2322 | the property *name* |
//! | one missing required property vs an inline object type | 2741 | binding name, or the whole `return` statement |
//! | two to five / six or more missing properties | 2739 / 2740 | binding name |
//! | call argument incompatible | 2345 | the argument expression |
//! | too many call arguments | 2554 | one span covering the excess arguments |
//! | too few call arguments | 2554 / 2555 | the whole call (`2555` — "at least" — when a rest parameter leaves the upper bound open) |
//! | arrow body against a contextually `void`-returning signature | none — the TS return-`void` exception | — |
//! | a call's explicit type arguments disagree with the callee's declared type-parameter count (P4.5a) | 2558 | the type-argument *list*, first argument start to last argument end |
//! | an explicit type argument violates its parameter's `extends` clause (P4.5a) | 2344 | the offending type argument |
//! | a plain `=` whose value does not fit the target's declared type | 2322 | the whole target expression (`x = 'a'` → `x`, `o.x = 'a'` → `o.x`) |
//! | a plain `=` whose target can never be written | 2364 | the whole target expression (`f = 1` → `f`) |
//! | an `as` assertion whose target and operand are related in neither direction | 2846 | the whole assertion expression (`v as number`, `(v) as number`, `<number>v`) |
//! | a call whose callee provably has no call signature | 2349 | the whole callee expression, parentheses included (`n`, `(n)`) |
//! | a `new` whose callee provably has no construct signature | 2351 | the whole callee expression, parentheses included (`new n`, `new (n)`) |
//!
//! ## The assignment family
//!
//! The first deliberate batch of *assignment* checks lives in
//! [`Context::check_assignment`]. Exactly one rule applies per **plain `=`**:
//!
//! * **2322** when the target is writable (a reference, a non-optional
//!   property access, or a non-optional element access) and the value's type
//!   is not assignable to the target's declared type;
//! * **2364** when the target can never be an assignment target (a literal, a
//!   call, a `new` expression, a conditional, a template, an arrow/function
//!   expression, or bare `this`).
//!
//! Both anchors are the *whole* target expression with its parentheses, which
//! is what the reference anchors on; the reference evidence, the probed
//! anchors and the message texts are in [`Context::check_assignment`]'s doc.
//! The target's declared type comes from inference's own result for that
//! expression, so a binding, an inline property and an array element take one
//! path, and [`Context::definitely_incompatible`]'s guards apply unchanged.
//!
//! The operator is selected by the HIR: `analysis::body` carries a distinct
//! `BinOp` variant per spelling, and the walk only enters the assignment rule
//! for the plain `Assign`, so a compound operator (`+=`, `??=`, ...) is left
//! to the residual below rather than checked as if it were `=`.
//!
//! ## Call-position type arguments (P4.5a)
//!
//! A call's type-argument list — written at the call site (`id<number>(1)`) or
//! inferred from the argument types when the source wrote none — instantiates
//! the callee's signature, and the call's own type *and* its argument
//! relations are read from the instantiated one. The substitution itself lives
//! in [`super::instantiate`]; the checker consumes the mapping inference
//! resolved ([`CallTypeArgs::mapping`]) so both stages read one instantiation.
//!
//! Reading the parameter list from the instantiated signature is what makes
//! `id<number>('a')` report against `number` rather than against the letter
//! `T`, and it is also what lets the report *exist*: a parameter type that
//! still carries an unresolved type parameter is treated exactly like a
//! recovery sentinel on either side of the relation
//! ([`Context::contains_recovery`]), so `T` never reaches a message and never
//! makes a relation definite.
//!
//! The two type-argument reports are keyed on the callee's **declared** list,
//! which only a reachable declaration provides
//! ([`CallTypeArgs::declared`]): an imported callee, a class or object-literal
//! method, a value typed by a function-type annotation, and a callee reached
//! through a parameter all answer "unknown", and silence there is a
//! documented loss rather than a guessed count. Their precedence is the
//! reference's (probed against DevEco 26.0.0.821 / TS 4.9.5 strict,
//! 2026-09-21):
//!
//! - a wrong **count** is 2558 and suppresses both the arity report and the
//!   argument relations (`id<number, string>()` is one 2558, no 2554;
//!   `plain<string>('a')` against a non-generic callee is one 2558, no 2345),
//!   while the call's own type still resolves for the enclosing relation
//!   (`const bad: string = pair<number>(1, 2);` is its 2558 *and* the
//!   declarator's 2322);
//! - a violated **constraint** is 2344 on the first offending type argument
//!   and suppresses the argument relations, but only once the arity fits
//!   (`f<string>()` against `f<T extends number>(x: T)` is one 2554);
//! - a constraint that *is* satisfied changes nothing, and an inferred type
//!   argument that violates one falls back to the constraint, which is what
//!   makes `f(1)` against `f<T extends string>(x: T)` report its argument
//!   against `string`.
//!
//! ## The call-target verdict
//!
//! Callability and constructability are **not** decided here. The shared
//! inference query classifies every call and `new` site's callee once
//! ([`crate::analysis::ty::callable`]) and records the verdict in
//! [`InferenceResult::call_targets`] ([`CallTarget`]); the instantiated
//! signature the site relates its arguments to stays where the overload query
//! already put it ([`InferenceResult::call_overloads`]'s selected candidate).
//! This stage consumes those records:
//!
//! * [`CallTargetVerdict::ValueNotCallable`] — TS 2348 on the whole **call**
//!   (`Value of type 'typeof A' is not callable. Did you mean to include
//!   'new'?`), the reference's answer to calling a class value;
//! * [`CallTargetVerdict::NotCallable`] — TS 2349 on the callee, and **no**
//!   argument/arity relation (there is no signature to relate to). The
//!   arguments are still walked, so a nested call's own report survives.
//! * [`CallTargetVerdict::NotConstructable`] — TS 2351 on the callee.
//! * [`CallTargetVerdict::Indeterminate`] — silence, and none of the call
//!   rules run: an unclassifiable callee has no signature this stage may trust.
//!   The one exception is the **multi-candidate overload refusal**
//!   ([`Indeterminate::Overload`]): the reference's answer there is its TS 2769
//!   family, and this stage renders that message from the shared selection
//!   record for the bounded shapes it can prove (`no-match`, 2–3 arity-viable
//!   candidates, declared primitive parameters — criterion 2). The
//!   selector itself stays silent; `ambiguous`, an undecidable relation and an
//!   exhausted budget never reach the report.
//! * [`CallTargetVerdict::Callable`] — the arity (2554/2555) and argument
//!   (2345) relations read the **selected** signature from
//!   [`CallTarget::verdict`]'s sibling record ([`CallOverload::selected`] and
//!   its candidates), which is the overload ordering's unique best candidate
//!   when the call resolved through a group and the callee's own instantiated
//!   function type otherwise. The first declaration of a group is never the
//!   answer: a **multi-candidate** group that selected nothing is
//!   [`CallTargetVerdict::Indeterminate`] ([`Indeterminate::Overload`]) and gets
//!   the 2769 report above instead of a relation against one declaration. Only a
//!   group of **one** candidate keeps the historical single-signature relation
//!   (that declaration *is* the group).
//!
//! A **`new` site** uses the same relation: the constructor signature the
//! shared query selected is related to the arguments exactly like a call's
//! with the whole `new` expression as the
//! too-many/too-few anchor and the argument as the 2345 anchor. A class's
//! constructor signatures are lowered by [`crate::analysis::body`] into the
//! module arena — the checker's inference entry has no nominal environment, so
//! the file's own declarations are the only source — and the same overload
//! ordering selects among them. A class with no constructor has the language's
//! implicit zero-argument constructor, so `class A {} new A(1)` reports 2554 —
//! **unless** the class has an `extends` base this file declares, in which case
//! the base's constructor signature is the one the derived class inherits; a
//! base this file cannot resolve (an ambient/SDK class, an expression base, a
//! heritage cycle) fails **closed**, so no 2554/2345 rests on a guess. A class
//! with bodyless constructor signatures is a multi-candidate group and answers
//! the 2769 report above when no candidate wins; an
//! implementation is never a candidate beside its signatures (its body is a
//! brace token pair, not a statement, so the classification reads the braces).
//!
//! ### The construct site's own type arguments
//!
//! A `new` expression writes a type-argument list just as a call does, and the
//! reference relates it to the **class's** declared type parameters — not to the
//! constructor's. The HIR carries the list ([`crate::analysis::body::Expr::New`]'s
//! `type_args`), inference records the class's declared parameters on the site
//! ([`CallTypeArgs`], the same record a call uses), and this stage therefore
//! runs the *same* 2558/2344 pair on both sites through
//! [`Context::check_call_relation`]'s `type_args` input:
//!
//! - `class A {} new A<number>('x')` is one 2558
//!   (`Expected 0 type arguments, but got 1.`) anchored on the written list, and
//!   the arguments are **not** related to a parameter;
//! - `class Box<T> { constructor(v: T) {} } new Box<number, string>(1)` is
//!   `Expected 1 type arguments, but got 2.`;
//! - a correct list is silent and substitutes into the constructor's
//!   parameters, so `new Box<number>('x')` is the reference's 2345 on the
//!   argument while `new Box<number>(1)` and an inferred `new Box(1)` are
//!   silent.
//!
//! The 2558 anchor is read from the lowered list, **not** from the text between
//! the callee and the `(`. The previous heuristic looked for a `<` in that gap
//! and, when it found one, **suppressed every argument relation** on the site —
//! which is exactly the 2345/2554 a well-counted `new Box<number>('x')` must
//! report, and which cannot be recovered from text: the list has to be the
//! site's own syntax.
//!
//! Two shapes stay **silent** and are registered as batch misses rather than
//! guessed: a class type parameter's `extends` clause is not lowered (so a
//! violated constraint is not this stage's 2344), and one declared parameter at
//! two argument positions leaves the substitution unprovable (the shared
//! `call_mapping` rule, which generic calls follow too).
//!
//! The message is the reference's two sentences, and the elaboration names the
//! **apparent** type (a primitive prints capitalised, `object` prints `{}`); a
//! type whose apparent spelling cannot be reproduced suppresses the diagnostic.
//!
//! ### What still stays silent
//!
//! Each row is a *missing* report chosen over a guessed one, and every row's
//! reference answer was probed against vanilla TypeScript 4.9.5 `strict`
//! (`crate::analysis::ty::callable` records the table):
//!
//! * **named references the declaration table cannot reach** — a class value, a
//!   class instance and a callable interface are answered from the callee's
//!   declaration since (2348, 2349/2351 and silence respectively),
//!   but a **parameter** annotated with a class, a **class expression**, a
//!   **type alias** used as a callee and a **namespace-qualified** or
//!   **SDK-declared** name stay undecided, each a registered batch miss;
//! * **unions and intersections** — the reference has three message shapes
//!   (`has no call signatures`, `No constituent of type … is callable`,
//!   `Not all constituents of type … are callable`) over a union member order
//!   this repository already records as unreproducible;
//! * **`null`/`undefined`** — the reference's 2721/2722 (and strict
//!   18047/18048) family, not 2349/2351;
//! * **a function-typed `new` callee** (a function declaration, an arrow, a
//!   method, a function-type annotation) — the reference's TS 7009, an
//!   implicit-`any` report outside this batch;
//! * **`unknown`/`any`, recovery and incomplete lowering** — nothing is
//!   provable, which is the fail-closed direction;
//! * **an inline type literal carrying a call or construct signature** —
//!   `{ (): void }`, `{ new (): Date }`: the signatures are not lowered, so the
//!   literal cannot be proven to lack one. The lowering records the fact
//!   ([`crate::analysis::body::TypeRef::Object`]) and the literal is answered as
//!   the recovery sentinel, so neither 2349/2351 nor the argument relation
//!   fires. A **signature-less** type literal (`{ a: number }`) keeps its
//!   2349/2351, and an **index signature** is modelled and spelled in the
//!   message.
//!
//! ## Precedence inside one return statement and one object literal
//!
//! The reference reports the *innermost* failing expression and never the
//! enclosing one as well, so both a `return` statement and an annotated
//! declarator check their value contextually first and only fall back to the
//! whole-expression relation when nothing contextual applied
//! ([`Outcome::Unchecked`]). The order is observable: `return ['a', 1]`
//! against `[string, number]` is accepted element-wise even though the
//! literal's inferred `(number | string)[]` type is not the tuple, and
//! `return { x: 'a' }` against `{ x: number }` reports at the property name,
//! not once for the property *and* once for the statement.
//!
//! The reference reports at most **one relation** diagnostic per call: the
//! first argument whose *relation* to its parameter fails stops the argument
//! list, whether the failure is the argument's own 2345 or a contextual 2322
//! inside a literal it types (`f([1, 'x'], 'b')` against `(number[], number)`
//! reports the element alone). A nested **call**'s own diagnostic is not a
//! relation failure: the reference still relates the call's declared type to
//! the parameter, so `f(h(), 'x')` with `h(a: number): number` is its 2554 on
//! `h()` *and* its 2345 on `'x'`, while the same source with a `void`-returning
//! `h` is the 2345 on `h()` *and* the 2554 on it, with `'x'` suppressed by the
//! failing relation. A call whose own count already fails reports the count
//! alone (`f(() => 'x', 1)` against a one-parameter callee is a single 2554)
//! and relates no argument of its own — the argument expressions are still
//! walked, so a nested call's diagnostics survive (`f(h(), 1)` reports `h`'s
//! arity *and* the outer count). All of these are probes against DevEco
//! 26.0.0.821 / TS 4.9.5 strict (2026-09-20), pinned by
//! `optional_and_rest_parameters_are_checked_from_the_declared_shape` and
//! `a_nested_calls_report_does_not_suppress_the_outer_relation`.
//!
//! Inside one object literal the reference reports one clause, in this order
//! (verified against TS 4.9.5 strict): a failing property type wins and
//! suppresses the rest; otherwise an excess property is reported once, naming
//! the first excess property in source order, and the missing-property clause
//! is suppressed; otherwise the missing properties are reported once. A
//! property type is compared through
//! [`is_assignable_to_optional_property`] when the target property is
//! optional: `a?: T` is `T | undefined` under strictNullChecks, so
//! `{ a: undefined }` fits `{ a?: number }` while the same value against
//! `{ a: number }` keeps its 2322.
//!
//! A **spread or computed member** lowers to a member with `name: None`
//! because it carries no static property name, and
//! [`Context::render_object_literal`] refuses to render such a member, so both
//! the excess- and the missing-property clause are skipped and the literal is
//! left to the property-type clause alone. That silence is a *message-fidelity*
//! trade, **not** reference behavior: probes against DevEco 26.0.0.821 /
//! TS 4.9.5 strict (2026-09-19) show the reference reporting `{ ...base }` with
//! `base: { y: number }` against `{ x: number }` as 2741 at the binding name
//! (`Property 'x' is missing in type '{ y: number; }' …`) and `{ ['x']: 'a' }`
//! against `{ x: number }` as 2322 at the computed key; the spread's own
//! properties would have to be merged into the rendered source type to print
//! that message, so the report is skipped and recorded as a loss below rather
//! than guessed.
//!
//! ## Message rendering
//!
//! Messages are rendered in TS `typeToString` style, not through
//! [`TyInterner::display`] (whose spellings are the hover contract): string
//! literals use double quotes (`"go"`), object literals use
//! `{ x: number; }` with a trailing semicolon (optional properties gain
//! `| undefined`, like the reference), and annotation targets render from
//! their lowered [`TypeRef`]s so union member order stays the *source* order
//! (`string | number`, not the canonical interned order). An argument target
//! reads the callee's parameter annotation when the callee is a name;
//! a target reached only through a member expression (or with no annotation
//! at all) falls back to the canonical interned order.
//!
//! A fresh literal **widens to its base primitive in the message unless the
//! target keeps literals** (TS rule): `const bad: boolean = 1` reports
//! `Type 'number' is not assignable to type 'boolean'.`, while
//! `const bad: 1 = 2` keeps `Type '2' is not assignable to type '1'.`
//!
//! A function type with parameters has no canonical rendering: the type core
//! deliberately erases parameter names while the reference spells them
//! (`(v: string) => void`). A relation message fills that gap from the
//! declaration instead — the target's [`TypeRef`] keeps its declared names,
//! an inline callable's parameter patterns supply the source's, and a read
//! uses its binding's annotation when that annotation is still the relation's
//! source (an unannotated same-body binding may use its initializer). A slot
//! no declaration proves (a reassigned binding, a function-declaration read,
//! a destructuring binding) is spelled `第 N 个参数`. The published text is
//! the reference's first line; its `Types of parameters ...` elaboration is
//! not reproduced. The optional-parameter rule
//! therefore now publishes `Type '(a: number) => void' is not assignable to
//! type '(a?: number | undefined) => void'.`
//!
//! The fallback is deliberately bounded. A nested function-typed parameter, an
//! unresolved type parameter, a method-signature object literal (which the
//! reference spells `m(): void`) and the argument (2345) relation keep the
//! earlier suppression. 's required-parameter rule treats a `...` target
//! slot as omittable, which is stricter than TS 4.9 only when the rest element
//! accepts the source's extra required parameters (`(a: number) => void`
//! against `(...xs: number[]) => void`); that shape withholds the report
//! rather than fabricating one, while a rest-element type mismatch still
//! publishes. The relation itself is unchanged.
//!
//! # Deliberate boundaries
//!
//! - **Named-type targets stay silent.** `interface`/`class`/type-alias
//!   targets intern as [`TyData::Reference`], and structural resolution is
//!   P4.5/P4.7 work, so [`Context::definitely_incompatible`] refuses to
//!   report against them at all. The relation is otherwise definite for a
//!   `null`/`undefined` source (strictNullChecks), which would make
//!   `type Maybe = string | null; const ok: Maybe = null;` a false 2322 —
//!   the guard is what keeps the documented boundary honest, and it is
//!   pinned by `named_targets_stay_silent_even_for_null`.
//! - **The module body is checked, with recorded losses at module level.**
//!   Every top-level statement that no declaration owns lowers into
//!   the synthetic module body ([`BodyMap::module_def`], P4.4c), so a bare
//!   `f('x');` — or a call inside a module-level `if`/`for`/`try` — reports
//!   exactly like a call inside a function, and the oracle cases anchored on a
//!   top-level statement (`fn-param-mismatch`, `fn-too-many-args`,
//!   `fn-void-arg-count`, `uni-call-arg-mismatch`, `fn-optional-arg-mismatch`,
//!   `fn-overload-no-match`, `fn-callback-return-mismatch`) are allowlisted.
//!   Module-level *declarations* keep their own defs and are deliberately
//!   excluded from the module body, so `let bad: number = 'a';` reports once,
//!   not twice.
//! - **Shapes the reference checks and this stage does not.** Every source
//!   below was probed against DevEco 26.0.0.821 / TS 4.9.5 strict
//!   (`tests/reference/types/type_oracle.js`, 2026-09-19) and is a *missing
//!   diagnostic*, not reference silence — each one predates P4.4c. The
//!   module-level entry points:
//!   - `export = f('a');` — an `ExportAssignment` is not a statement kind, so
//!     nothing lowers it: reference TS 1203 at `1:0..1:16` **and** 2345 at
//!     `1:11..1:14` (the argument).
//!   - `namespace N { f('y'); }` and `declare module 'm' { f('y'); }` bodies
//!     own no def: reference 2345 at `1:16..1:19`, and for the ambient form
//!     1036 at `1:21..1:22` as well (2345 at `1:23..1:26`).
//!   - class, struct and `@Builder` **member functions** (`class B { n() {
//!     f('x'); } }` — reference 2345 at `1:18..1:21`), **class field
//!     initializers** (`class A { f: number = 'a'; }` — reference 2322 at
//!     `0:10..0:11`, the name `f`) and **object-literal method bodies**
//!     (`const o = { m() { const bad: number = 'a'; } };` — reference 2322 at
//!     `0:24..0:27`): member scopes are not yet linked to ItemTree ids, so they
//!     own no def.
//!   - ~~a constructor-argument call~~ — **delivered**:
//!     §2 lowered a class's constructor signatures into the module arena and
//!     the `new` arm relates them through the same relation a call uses, so
//!     `class A { constructor(x: number) {} }` + `new A('a');` reports the
//!     reference's 2345 at `1:6..1:9`. The constructor's **type-argument**
//!     list (`new A<number>(…)`) is part of the HIR now: the count
//!     is related to the class's declared parameters, see *The construct site's
//!     own type arguments* above.
//!   - a **function-expression declarator**: `const g = function (x: number):
//!     number { return x; }; g('x');` — reference 2345 at `1:2..1:5`, and the
//!     body's own `const bad: number = 'a'` is reference 2322 at
//!     `0:39..0:42`. Only the *arrow* declarator form is lowered into a body
//!     def.
//!   - **top-level `await`** — `async function f(): Promise<void> {}` +
//!     `await f();` is reference 1375 at `1:0..1:5` *because the standalone
//!     oracle file has no imports or exports* and is therefore a script. This
//!     one is environment-sensitive: a real module file may allow top-level
//!     await (and ArkTS restricts it separately as a 2001), so it is a loss
//!     only in the script-shaped input.
//!   - **grammar-level statements at file scope** — the module body lowers
//!     `return 1;` / `break;` / `continue;` as ordinary statements, but the
//!     reference reports their placement (1108 at `0:0..0:6`, 1105 at
//!     `0:0..0:6`, and **1104** at `0:0..0:9` respectively) and this stage has
//!     no rule for them.
//!   - `delete` on a non-optional operand — `declare const o: { a: number };
//!     delete o.a;` is reference 2790 at `1:7..1:10`; no `delete` rule exists.
//! - **A `with` block inverts the argument rule** (recorded divergence, not a
//!   loss). `function f(x: number) {}` + `with ({}) { f('y'); }` is reference
//!   1101 at `1:0..1:4` and 2410 at `1:0..1:9` and **no** 2345 — symbols in a
//!   `with` block are `any`, so the argument is not checked — while this stage
//!   reports 2345 at `'y'`. The input is invalid in both strict mode and ArkTS
//!   (`with` is a 2001 restriction), so the divergence cannot be reached from
//!   valid code, and it already existed for function bodies before P4.4c.
//! - **A void-returning call used as a value keeps only the argument report**
//!   (recorded divergence). `function f(x: number) {}` +
//!   `const n: number = f('x');` is reference 2322 at `1:6..1:7` (`Type
//!   'void' is not assignable to type 'number'.`) **and** 2345 at
//!   `1:20..1:23`; this stage reports only the 2345, because inference does not
//!   give the call a `void` type in value position (P4.3). The same shape
//!   inside a function body behaves identically.
//! - **The assignment family covers plain `=` only.** The 2322/2364 rules of
//!   [`Context::check_assignment`] are delivered; a compound operator
//!   (`x += v`, `x ??= v`, ...) stays silent because the reference relates the
//!   *compound operation's result type* to the target (so `let s: string;
//!   s += 1;` is legal while `let x: number; x += 'a';` is a 2322), and the
//!   body HIR carries a distinct `BinOp` variant the walk does not route here.
//!   Also silent: optional-access targets (`o?.x = v`, the reference's 2779),
//!   destructuring targets, named targets (opaque, see below), read-only
//!   properties (the reference reports 2540 and suppresses 2322; `readonly`
//!   is not modelled, so a mismatched value against a read-only inline
//!   property is reported as 2322 here), class/struct member bodies (`this.n
//!   = v` in a method owns no def yet), and a union target reached without an
//!   annotation rendering in canonical interned order. Each is recorded in
//!   [`Context::check_assignment`]'s doc list.
//! - **Recovery types never diagnose.** `TyData::Error` and
//!   `TyData::Unknown` are inference's recovery sentinels as much as they
//!   are the `error`/`unknown` types, so a check whose source type is one of
//!   them stays silent (a 2322 on an unresolved name would be a false
//!   positive) — and so does a source that merely *contains* one, because
//!   compound construction propagates the sentinel inward: `[...parts]`
//!   infers `unknown[]`, which the relation would otherwise prove is not
//!   `number[]`. Lost for now: `const u: unknown = 1; const n: number = u;`,
//!   and a genuine `unknown` *property value* keeps the literal's
//!   missing-property clause instead of the reference's property-type 2322
//!   (`{ x: number; y: number } = { x: u }` reports 2741 here).
//! - **A union source the flow query did not narrow exactly stays
//!   ambiguous.** The reference narrows a union-typed read before relating it,
//!   and the narrowed type is one of the union's members. Where the read is one
//!   the shared flow query answers *exactly* — a `null`/`undefined`
//!   comparison, including one that removed nothing — the relation is checked
//!   over that answer like any other type (`flow-compare-no-overlap`:
//!   `string | null` against `string` reports the trailing `return v;`). Every
//!   other read keeps the declared-union guard, so a report requires a source
//!   *no* member satisfies ([`Context::narrowing_may_apply`]): `function
//!   f(v: string | number): string { if (typeof v === 'string') { return v; }
//!   return 'n'; }` is accepted by TS 4.9.5 strict and stays silent here, and
//!   so do an unmodelled comparison (`if (v === c) { return v; }`), a read only
//!   a filtering fact decided where the reference rewrites a member instead
//!   (`if (v) { … }` on `string | boolean`), and a relation over an expression
//!   that is not a read at all. Only ever a missing diagnostic.
//! - **A spread or computed object member loses the excess/missing clauses.**
//!   The member itself is kept (a member with `name: None` is what stops
//!   `{ ...base }` from looking like `{}`), but those clauses need the
//!   literal's source rendering and a member without a name has none, so their
//!   reports are skipped. Probed losses, all on code the reference rejects
//!   (DevEco 26.0.0.821 / TS 4.9.5 strict, 2026-09-19): `{ ...base }` with
//!   `base: { y: number }` against `{ x: number }` (reference 2741 at the
//!   binding name), the same with two required properties (2741), a dynamic
//!   computed key with a literal excess member `{ [k]: 1, y: 2 }` (2322 at
//!   `y: 2`, key typed `number`), and `{ ['x']: 'a' }` against
//!   `{ x: number }` (2322 at the computed key, which the reference resolves
//!   to a named property). The property-type clause for *named* members of
//!   such a literal still fires. A **dynamic** computed key is a loss too:
//!   `let k: string; const o: { x: number } = { [k]: 1 };` is 2741 at the
//!   binding name in the reference (`Property 'x' is missing in type
//!   '{ [x: string]: number; }' …`), while a *literal* computed key that
//!   resolves to a satisfied name (`const k = 'x'`) is genuinely silent in
//!   both. Printing the losses faithfully needs the spread's properties merged
//!   into the rendered source type (and a literal computed key resolved to its
//!   name), which is object-type work.
//! - **An object literal in *argument* position keeps the declarator code.**
//!   The excess clause is 2322 there, while the reference reports the whole
//!   argument as 2345 (`function f(o: { x: number }) {}` +
//!   `const v = f({ x: 1, y: 2 });` → reference `2345` at UTF-16 `52..56` with
//!   the excess suffix, this stage `2322` at the same range). Same anchor,
//!   different code; the message body is otherwise faithful. Recorded as P2 in
//!   the gap plan, not fixed here.
//! - **The declared parameter shape is modelled, so arity and argument
//!   types follow it.** The body HIR records `?`, a default initializer, and
//!   a `...` marker per parameter, and they reach [`FnParam`]: a parameter is
//!   optional when it carries `?` **or** a default, and a **trailing** rest
//!   parameter absorbs every argument from its position on (each related to
//!   the declared *element* type). The minimum argument count is one past the
//!   last parameter that can neither be omitted nor absorb arguments, the
//!   maximum is the parameter count unless that trailing rest parameter makes
//!   it unbounded, and the callee's declaration site is irrelevant: locals,
//!   file-level functions and function-typed values are all checked
//!   (`fn-too-few-args`, `fn-required-arg-missing`, `prim-arg-undefined` and
//!   `fn-rest-arg-mismatch` are allowlisted on that basis). What is *not*
//!   modelled, each probed against the reference (DevEco 26.0.0.821 /
//!   TS 4.9.5 strict, 2026-09-20):
//!   - a parameter with a default and **no** annotation still infers
//!     `unknown`, so the reference's argument mismatch against the
//!     initializer's widened type is missing (`function f(a: number, b = 0)
//!     {}` + `f(1, 'x')` → reference 2345 at `'x'` against `number`, silent
//!     here);
//!   - the parameter-list grammar the reference rejects is diagnosed by the
//!     **syntax** stage here, not by this one: the parser reports a rest
//!     parameter that is not last, that has an initializer, or that is
//!     optional, and a required parameter that follows an optional one, as
//!     parse errors (`tests/syntax/statements.rs` pins all four). The reference
//!     surfaces the same conditions as *semantic* 1016/1014/1047/2370, so
//!     against the checker baseline they are missing from this stage. On such
//!     sources this stage either stays silent or reports a count-based
//!     diagnostic; an interior rest marker (`(...xs: T[], y: U)`) keeps the
//!     declared parameter types, which is what the reference relates
//!     positionally in that case;
//!   - a `...` marker inside a *function type annotation*
//!     (`const f: (...xs: number[]) => void = …`) **is** lowered — the
//!     type-reference parameter list records `?` and `...` like a declared
//!     parameter — so the annotation's own arity is the reference's
//!     (`cb()` against `(...xs: number[]) => void` is silent, and
//!     `(a: number, ...xs: number[])` reports the 2555 "at least 1"). What
//!     stays unmodelled there is the parameter *name*: a function type printed
//!     in a message is suppressed rather than rendered without it, which is
//!     why the declaration-side relation
//!     `const bad: (xs: number[]) => void = (...xs: number[]) => {};` is 2322
//!     in the reference and silent here;
//!   - a **tuple** rest parameter or a non-array rest type has no element type
//!     here, which leaves its arguments unchecked rather than guessed;
//!   - a spread argument (`f(...xs)`) hides the count and the argument types:
//!     the reference reports 2556 for the non-rest shapes, this stage stays
//!     silent;
//!   - member calls are reached only over object literals, and the reference
//!     starts the too-few span at the property name (`o.m()` at `m()`), which
//!     the HIR carries no range for: the report is anchored on the whole call
//!     instead. **Class methods** through an instance still have no signature
//!     here (P4.5/P4.7, no nominal environment); a **constructor** does — its
//!     signature is lowered into the module arena.
//! - **A negated literal annotation lowers to its literal type**, so
//!   `const bad: -1 = 1;` is reported exactly like the reference
//!   (`lit-negative-mismatch`, allowlisted).
//! - **What call-position type arguments still cannot reach.** Each source
//!   below was probed against the reference; the report it produces is a
//!   *missing* diagnostic, not reference silence:
//!   - a **class method** reached through an instance has no type-parameter
//!     surface in this stage (the member's declaration list is not lowered), so
//!     `c.pick<number, string>([1], 0)` stays silent where the reference
//!     reports 2558 (and, for a well-counted call, the method's own return
//!     relation). An **object-literal method** and a **constructor** used to be
//!     in this list too; both are structured declarations now, so each reports
//!     its declared count — the constructor through the class's own list (see
//!     *The construct site's own type arguments* above);
//!   - a value whose type comes from a **function-type annotation**
//!     (`const f: <T>(x: T) => T = …; f<number>(1);`, or the non-generic
//!     `const f: (x: number) => number = …; f<number>(1);`) — the annotation's
//!     own type-parameter list is not lowered, so both the count and the
//!     substitution are unknown here;
//!   - a callee reached through a **parameter** of the enclosing function
//!     (`function h(cb: (x: number) => number) { cb<number>(1); }`, the
//!     reference's 2558);
//!   - a **constrained generic arrow**. An arrow's type-parameter list is
//!     bare tokens (the parser builds no `TypeParameterList` node for it, and
//!     the parser is out of this milestone's scope), so its names are read
//!     from those tokens and its `extends` clause is not readable at all: the
//!     count and the substitution are exact, but a violating type argument is
//!     reported as the argument relation it produces
//!     (`const g = <T extends number>(x: T): T => x; g<string>(1);` is the
//!     reference's 2344 on `string` and this stage's 2345 on `1`) instead of
//!     as 2344;
//!   - a **spread argument** hides the type it expands to, so no type
//!     parameter is inferred from it (the reference reports its own 2556);
//!   - inference **gives up** when a type parameter has disagreeing
//!     candidates (`function f<T>(x: T, y: T): void {} f(1, 'a');` is the
//!     reference's 2345 against `number`, because it keeps the first
//!     candidate), when it appears in no parameter position
//!     (`function f<T>(x: number): T` called `f(1)` is silent in the
//!     reference too), when it is only reachable through an object literal's
//!     property or a callback, when it occurs in a nested position *as well
//!     as* a direct one (`function f<T>(o: { v: T }, n: T): void {} f({ v:
//!     1 }, 1);` is reference-valid: the reference reads a candidate from the
//!     property too, and inferring from `n` alone would relate the literal
//!     `1` to the widened `number` property), and when an argument's type
//!     carries a recovery sentinel. Only direct `x: T`, `xs: T[]` and
//!     `xs: Array<T>` positions are inferred — a partial or guessed
//!     instantiation could fabricate a report, and a missing one cannot;
//!   - a **local callee whose declaration carries no lowerable list** — a
//!     parameter, or an annotated declarator with no initializer — reports
//!     nothing: the count is unknown, so no 2558 is invented from a
//!     same-named module declaration (`function f<T>(x: T): T { return x; }
//!     function h(f: (x: number) => number): void { f<number>(1); }` is the
//!     reference's `Expected 0 type arguments` and this stage's silence);
//! - **A `= Default` clause bounds the type-argument count.** The accepted
//!   count is the range `[leading parameters without a default, all
//!   parameters]`, so `<T, U = string>` accepts one or two arguments and
//!   reports `Expected 1-2 type arguments` otherwise; a defaulted tail also
//!   makes a *partial* list legal, and every written argument is still
//!   instantiated and still checked against its constraint. The default's
//!   *type* is not lowered, so an omitted argument leaves its parameter
//!   un-substituted (silence) instead of taking the default.
//! - **A parser defect can inflate the parameter count.** An annotation of
//!   the shape `{ … }[]` lowers as `{ … }` plus a separate
//!   `ArrayBindingPattern` node, which this stage reads as one more required
//!   parameter: `function f(n: number, o: { v: number }[]): void {}` has
//!   three parameters here, so `f(1, [])` is reported as
//!   `Expected 3 arguments, but got 2.` where the reference is silent. The
//!   tree is the parser's, and the fix belongs there (and to the annotation
//!   lowering that must then own the `[]`); the sibling spelling
//!   `Array<{ … }>` is unaffected.
//! - **Two message-fidelity limits reach instantiated targets.** A union type
//!   argument prints in the *source's* member order only when the parameter
//!   type is exactly the type parameter (the call's own type argument is then
//!   the target's annotation); otherwise, and for every inferred target, the
//!   canonical interned order applies, and the reference prints TS's own
//!   `string | number`-style order, so `take<number | string>(true)` prints
//!   `number | string` here and `string | number` in the reference. A
//!   *tuple* target prints the reference's first line but not its
//!   `Type at position 0 …` elaboration
//!   (`gen-tuple-generic-mismatch`), exactly like the union-target
//!   elaborations recorded below.
//! - **Union source member order is not reproducible.** When the *source*
//!   type of a 2322 or 2345 message is a union, the reference spells its
//!   members in TS's internal `typeToString` order — which is neither the
//!   interned canonical order (by variant rank) nor the annotation's
//!   declaration order, but follows the union's construction path through
//!   inference (property access across discriminated members, flow narrowing,
//!   etc.). Three baseline cases demonstrate the divergence:
//!   `flow-compare-no-overlap` declares `string | null` and the reference
//!   spells `string | null` (declaration order); `flow-optional-number-return`
//!   declares `v?: number` and the reference spells `number | undefined`
//!   (declaration order); but `flow-discriminant-union-return` derives
//!   `number | string` from property access across two types and the reference
//!   spells `string | number` (neither declaration nor rank order). Because
//!   the order cannot be derived from available data, this implementation
//!   approximates TypeScript's internal union member ordering based on
//!   TypeFlags (string, number, boolean, bigint, symbol, then null/undefined
//!   last). The approximation matches the reference for common cases but may
//!   diverge for complex union shapes. The member explanation line the
//!   reference appends for union sources (`Type 'null' is not assignable to
//!   type 'string'.`) is emitted by selecting the first failing member in the
//!   display order.
//! - **`as const` does not stop literal widening** (P4.3 inference), so
//!   `const obj = { kind: 'a' } as const; const k: 'a' = obj.kind;` reports a
//!   2322 the reference does not (`lit-const-object-as-const`, recorded in
//!   `KNOWN_TYPE_FALSE_POSITIVES`), and the negative twin
//!   `lit-const-object-prop-mismatch` prints `string` where the reference
//!   prints `"a"`. Inference owns the fix.
//! - **Tuple arity is not checked.** The reference reports a whole-literal
//!   2322 carrying `Source has N element(s) but target requires M.`; P4.4b
//!   only compares positions that both sides have, and reports nothing when
//!   every covered position fits (`prim-tuple-arity-mismatch` excluded).
//! - **A callable that only its own return type describes is not reported
//!   against a non-callable expectation.** For
//!   `const bad: number = () => 1;` the reference anchors at the arrow
//!   expression (`() => 1`) but for `const bad: number = function () { return
//!   'a'; };` at the binding name (`bad`); with the arrow's own return
//!   annotation not reaching the interned signature at all
//!   (`const f = (): string => 1;` is silent here though the reference
//!   reports it), P4.4b leaves both shapes to a later batch rather than
//!   guessing an anchor. The *contextual* shapes the acceptance covers
//!   (`const bad: () => number = () => 'x';`) are checked, and a target that
//!   names a parameter-less function type is reported at the binding name
//!   (`const bad: () => number = 1;`), which is what the reference does too.
//! - Not in this batch: overload resolution, named-type (class/interface/
//!   type-alias) generic instantiation, conditional/mapped/indexed types,
//!   control-flow narrowing, the `2339`/`2540`/`2820`-family codes the
//!   baseline also carries, and the compound/destructuring/optional-access
//!   half of the assignment family ( delivered the plain-`=` half;
//!   see [`Context::check_assignment`]).
//!
//! # Totality
//!
//! The body walk and the message renderers are depth-capped: a malformed or
//! oversized body yields fewer diagnostics, never a panic and never an
//! unbounded traversal. Results are deterministic — the same parse output
//! always produces the same diagnostics, which the pipeline then dedupes and
//! stably sorts.

use std::collections::HashSet;

use crate::analysis::body::{
    BinOp, BodyMap, BodyOwner, Callable, Declarator, DefWithBody, Expr, ExprId, Lit, ObjectMember,
    Pat, PatId, TypeParamDecl, TypeRef, TypeRefId,
};
use crate::analysis::def_map::Space;
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::infer::{
    CallOverload, CallTarget, CallTypeArgs, InferenceResult, infer_def, infer_def_counted,
    module_unassigned_reads, module_unassigned_reads_counted, return_annotation_ty, type_ref_ty,
};
use crate::analysis::item_tree::ImportedName;
use crate::analysis::query::{LoweredFile, QueryCounters};
use crate::analysis::scope::Scope;
use crate::analysis::symbol::{Namespace, SymbolKind};
use crate::analysis::{BuiltinAugmentationSource, BuiltinAugmentations};
use crate::syntax::ParseOutput;
use crate::text::TextRange;

use super::assignability::{
    Verdict, check_object_literal, is_assignable, is_assignable_to_optional_property,
};
use super::{
    CallTargetVerdict, FunctionSig, Indeterminate, IndexSignature, ObjectProp, TyData, TyId,
    TyInterner, callable, instantiate,
};
use qualified::QualifiedMemberResolver;

mod check;
mod members;
mod nullish;
pub mod qualified;
mod render;
mod walk;

/// Maximum body-walk recursion depth. Lowered bodies are already depth-capped
/// by construction (`analysis::body`'s `MAX_LOWER_DEPTH`, 192 — itself a stack
/// bound for a 2 MiB worker thread), so this second cap is defence in depth
/// rather than a reachable bound: it keeps the walk total for a body built by
/// anything other than the lowering walker, mirroring the assignability
/// module's guard.
const MAX_WALK_DEPTH: usize = 256;

/// Maximum depth the message renderers expand. Deeper types cannot be
/// rendered faithfully, so the diagnostic is suppressed instead.
const MAX_RENDER_DEPTH: usize = 64;

/// Type diagnostics for one parsed file, in traversal order (the pipeline
/// finalizes them with dedupe and stable sort). Empty when the file has no
/// body to check; callers gate this stage on the language mode (module docs).
///
/// The **snapshot-less** entry: it takes the file's lowering from
/// [`LoweredFile::lower`] — the crate's one lowering site — and counts
/// nothing. The snapshot-driven form is [`type_diagnostics_counted`].
pub fn type_diagnostics(parsed: &ParseOutput) -> Vec<Diagnostic> {
    let lowered = LoweredFile::lower(parsed);
    // This entry has no borrowed source to hand down, so the CST's own
    // reconstruction is the text (its docs: "Its text always reconstructs the
    // parser input"). The pipeline entry takes the snapshot's text instead, so
    // the production path allocates nothing here.
    let source = parsed.green.text();
    // The same scope the pipeline binds, so the value-use rule resolves an
    // occurrence's own binding on both entries instead of answering from the
    // module-level import table alone (which cannot see a shadowing local).
    let scope = crate::analysis::scope::bind_parsed(parsed);
    // The pure entry has no project beyond the parsed file, so it passes no
    // project fact and the stage builds the file-local one.
    let body = BodyMap::lower_from(parsed, &lowered);
    type_diagnostics_inner(parsed, &body, None, &source, &scope, None, None)
}

/// Whether a type diagnostic exists only because `strictNullChecks` is on.
///
/// A project may inherit `strictNullChecks: false` from its `tsconfig.json`.
/// The type checker keeps its strict relation as its internal contract (many
/// positive answers and overload choices are defined on it); this predicate
/// removes the reports that the non-strict reference would not publish:
///
/// * the whole possibly-null/undefined family (18047/18048/18049);
/// * an assignment or argument whose **source** is only `null`, `undefined`
///   or `void` (the direct `const s: string = null` case). A union that also
///   contains a non-nullish member keeps its diagnostic: removing that one
///   would hide a real mismatch.
///
/// Nested property failures are deliberately left in place. They are not the
/// direct nullish assignment this setting governs, and suppressing them from
/// the rendered message would require the structured source type the report no
/// longer carries.
pub fn disabled_by_non_strict_null_checks(diagnostic: &Diagnostic) -> bool {
    if matches!(
        diagnostic.code,
        DiagnosticCode::TypePossiblyNull
            | DiagnosticCode::TypePossiblyUndefined
            | DiagnosticCode::TypePossiblyNullOrUndefined
    ) {
        return true;
    }
    let prefix = match diagnostic.code {
        DiagnosticCode::TypeNotAssignable => "Type '",
        DiagnosticCode::TypeArgumentNotAssignable => "Argument of type '",
        _ => return false,
    };
    let Some(rest) = diagnostic.message.strip_prefix(prefix) else {
        return false;
    };
    let Some((source, _)) = rest.split_once("' is not assignable") else {
        return false;
    };
    source
        .split('|')
        .all(|member| matches!(member.trim(), "null" | "undefined" | "void"))
}

/// [`type_diagnostics`] over the **shared** body map of `parsed`, under a
/// snapshot's counters: the same diagnostics, with every [`infer_def`] call
/// recorded as the query execution it is.
///
/// `body_map` is the file's lowered bodies, taken by the caller from
/// [`AnalysisSnapshot::body_map_of`] — the snapshot's body entry into the
/// host-owned [`SemanticCache`](crate::analysis::semantic_cache::SemanticCache) — so
/// a file this request already loaded or checked has its bodies lowered once
/// for every reader, and a later snapshot of unchanged inputs reuses them
/// This stage does not lower the bodies itself and does not count
/// a `Body` execution of its own: that moves where the key is, in the host-
/// owned semantic cache. Recording cannot change the diagnostics (see
/// [`crate::analysis::query`]).
///
/// `source` is the very text `parsed` was produced from (the caller's
/// [`ParseOutput`]-owning `Parsed::text`), which the assignment rule reads an
/// operator spelling from; passing it keeps that rule allocation-free.
///
/// `scope` is the file's bound scope, which the pipeline's declaration stage
/// already built (`analysis::scope::bind_parsed`); the value-use rule of the
/// type-only import check reads it to resolve an occurrence to its own
/// binding, so a same-named local shadows the import rather than being
/// reported. Passing the pipeline's own scope keeps the two stages from
/// binding the module twice.
///
/// `resolver` answers the qualified-member rule's one question that leaves the
/// checked file — whether the namespace an **import binding** names declares a
/// member. It is `None` on entries with no module graph: the
/// rule's local half then still reports, and every imported head stays silent
/// rather than being guessed at.
///
/// [`AnalysisSnapshot::lowering_of`]:
///     crate::analysis::snapshot::AnalysisSnapshot::lowering_of
pub fn type_diagnostics_counted(
    parsed: &ParseOutput,
    body_map: &BodyMap,
    counters: &QueryCounters,
    source: &str,
    scope: &Scope,
    resolver: Option<&dyn QualifiedMemberResolver>,
    augmentations: Option<&dyn BuiltinAugmentationSource>,
) -> Vec<Diagnostic> {
    type_diagnostics_inner(
        parsed,
        body_map,
        Some(counters),
        source,
        scope,
        resolver,
        augmentations,
    )
}

fn type_diagnostics_inner(
    parsed: &ParseOutput,
    map: &BodyMap,
    counters: Option<&QueryCounters>,
    source: &str,
    scope: &Scope,
    resolver: Option<&dyn QualifiedMemberResolver>,
    augmentations: Option<&dyn BuiltinAugmentationSource>,
) -> Vec<Diagnostic> {
    let mut interner = TyInterner::new();
    let mut results = Vec::with_capacity(map.def_count());
    let mut return_tys = Vec::with_capacity(map.def_count());
    for index in 0..map.def_count() {
        results.push(match counters {
            Some(counters) => infer_def_counted(map, index, &mut interner, counters),
            None => infer_def(map, index, &mut interner),
        });
        // A def's declared return annotation has no expression carrying it,
        // so it is interned through the same resolution inference uses.
        let ret = map
            .def_at(index)
            .expect("def index")
            .body
            .ret
            .map(|type_ref| type_ref_ty(map, index, type_ref, &interner));
        return_tys.push(ret);
    }

    // The module's own flow container spans the top-level items the lowering
    // splits across defs, so its definite-assignment pass is a
    // file-level walk of its own; the marks it returns are merged into the
    // results of the defs whose arenas own the reads. Merging by expression id
    // is also what keeps the module body's statements from being reported
    // twice: the per-def walk and the module walk agree on every read they
    // both reach, and one slot per read can hold one mark.
    let module_marks = match counters {
        Some(counters) => module_unassigned_reads_counted(map, &mut interner, counters),
        None => module_unassigned_reads(map, &mut interner),
    };
    for (index, expr, declaration) in module_marks {
        if let Some(mark) = results
            .get_mut(index)
            .and_then(|result| result.unassigned_reads.get_mut(expr.index()))
        {
            *mark = Some(declaration);
        }
    }

    // The pure entry has no project beyond the parsed file, so its fact is the
    // file's own global declarations; the production entry passes the
    // snapshot's project-wide source (which includes this file).
    let local_augmentations;
    let augmentations: Option<&dyn BuiltinAugmentationSource> = match augmentations {
        Some(source) => Some(source),
        None => {
            local_augmentations = crate::analysis::LocalAugmentations(
                BuiltinAugmentations::of_module(&parsed.module, source, false),
            );
            Some(&local_augmentations)
        }
    };
    let context = Context {
        map,
        types: &interner,
        results: &results,
        return_tys: &return_tys,
        source,
        scope,
        augmentations,
    };
    let mut diagnostics = Vec::new();
    for index in 0..context.map.def_count() {
        context.check_def(index, &mut diagnostics);
    }
    // The qualified type-name rule reads the same
    // lowering the body walk just used: one pass over every def's type-reference
    // arena, beside the expression walk rather than inside it, because a type
    // annotation is not reached by any expression.
    context.check_qualified_members(resolver, &mut diagnostics);
    // The definite-assignment rule reads the marks the
    // inference pass left on the same shared results, one report per marked
    // read, anchored where the reference anchors it.
    context.check_definite_assignment(&mut diagnostics);
    diagnostics
}

/// A lowered annotation together with the def whose arena owns it. A call
/// target's annotation lives in the *callee's* def, not in the def being
/// checked, so the owner travels with the id.
#[derive(Clone, Copy)]
struct Annotation {
    owner: usize,
    type_ref: TypeRefId,
}

/// One expected type: the interned target, the annotation it came from (for
/// faithful rendering), and where a missing-property diagnostic anchors.
#[derive(Clone, Copy)]
struct Expected {
    ty: TyId,
    annotation: Option<Annotation>,
    missing_anchor: Option<TextRange>,
}

/// What one walk step concluded about the expression's *own* relation to the
/// context it was handed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Outcome {
    /// No contextual relation applied here, so a caller may still check the
    /// whole expression (`check_whole`, or a 2345 argument report).
    Unchecked,
    /// The expression's own relation was checked contextually and stayed
    /// silent. A caller must not add a whole-expression diagnostic: the inner
    /// check already covered the relation, and silence is one of its
    /// verdicts. Without this, `const tup: [string, number] = ['a', 1]` would
    /// be reported once per element *and* once for the literal as a whole
    /// (whose inferred `(number | string)[]` type is not a faithful source
    /// rendering of a tuple literal).
    Checked,
    /// The expression's own relation was checked and reported.
    Reported,
}

impl Outcome {
    fn reported(self) -> bool {
        self == Outcome::Reported
    }
}

/// The two contextual targets one walk step may carry: what the expression is
/// being checked *as*, and what its enclosing callable returns. They travel
/// together because every container hands one or both down to its children.
#[derive(Clone, Copy, Default)]
struct Targets {
    expected: Option<Expected>,
    ret: Option<Expected>,
}

/// Read-only view over one file's lowered bodies, inference results, and the
/// def return annotations interned alongside them.
struct Context<'a> {
    map: &'a BodyMap,
    types: &'a TyInterner,
    results: &'a [InferenceResult],
    return_tys: &'a [Option<TyId>],
    /// The file's own text. The assignment rule's operator lookup
    /// ([`Context::is_simple_assignment`]) reads it as a defensive consistency
    /// check between the HIR's [`BinOp`] spelling and the source gap; the
    /// member and qualified-name readers use it too. Nothing here is IO — the
    /// text is the parse output this stage already holds.
    source: &'a str,
    /// The file's bound scope, read by the type-only import value-use rule
    /// ([`Context::check_type_only_value_use`]) to resolve an occurrence to
    /// its own binding. The scope layer is the crate's one position-aware
    /// resolver, so a local that shadows an import is answered here instead of
    /// being guessed from the module-level tables.
    scope: &'a Scope,
    /// The project-wide augmentation fact, asked **only** when a
    /// primitive/`object` member absence is about to be published (
    /// a file with no such candidate never pays for the project
    /// fact's build. `None` keeps the pinned surface un-augmented, which is
    /// what a test harness that supplies no project means.
    augmentations: Option<&'a dyn BuiltinAugmentationSource>,
}

impl Context<'_> {
    fn def(&self, index: usize) -> &DefWithBody {
        self.map.def_at(index).expect("def index")
    }

    fn expr(&self, index: usize, id: ExprId) -> Option<&Expr> {
        self.def(index).body.exprs.get(id.index())
    }

    fn expr_ty(&self, index: usize, id: ExprId) -> Option<TyId> {
        self.results[index].expr_tys.get(id.index()).copied()
    }

    fn expr_range(&self, index: usize, id: ExprId) -> Option<TextRange> {
        self.def(index).source_map.expr_range(id)
    }

    /// Whether the read at `id` is the shared flow query's answer for its
    /// binding — a narrowing the model performs exactly, including a nullish
    /// comparison that removed nothing (see
    /// [`InferenceResult::narrowed_reads`]).
    fn narrowed_read(&self, index: usize, id: ExprId) -> bool {
        self.results[index]
            .narrowed_reads
            .get(id.index())
            .copied()
            .unwrap_or(false)
    }

    /// Whether the read at `id` names a binding a prior assignment **wrote**
    /// (see [`InferenceResult::reassigned_reads`]): the reference's type for
    /// such a read is the assigned type this stage does not consume here, so the
    /// declared type is no longer the value's type and a rule reading meaning
    /// out of the declaration must fail closed.
    fn reassigned_read(&self, index: usize, id: ExprId) -> bool {
        self.results[index]
            .reassigned_reads
            .get(id.index())
            .copied()
            .unwrap_or(false)
    }

    /// Whether the read at `id` names a binding the flow model **never
    /// engaged** (see [`InferenceResult::declared_only_reads`]): no narrowing
    /// fact was applied to it and no condition mentioning it was read, so the
    /// read observes exactly the declared type with no reference-side narrowing
    /// this model could not name.
    fn declared_only_read(&self, index: usize, id: ExprId) -> bool {
        self.results[index]
            .declared_only_reads
            .get(id.index())
            .copied()
            .unwrap_or(false)
    }

    /// The pattern that declared the binding a plain name read resolved to,
    /// when the pattern wrote an annotation (see
    /// [`InferenceResult::declared_reads`]). The pattern's own type is the
    /// binding's **declared** type, which an assignment target relation needs
    /// while a read observes the flow type.
    fn declared_pattern(&self, index: usize, id: ExprId) -> Option<PatId> {
        self.results[index]
            .declared_reads
            .get(id.index())
            .copied()
            .flatten()
    }

    /// Whether the read at `id` is one the relation may consume as the
    /// reference's own type at this position: either the shared flow query
    /// decided it exactly ([`Context::narrowed_read`]), or it is a member
    /// projection the shared inference query computed exactly over a receiver
    /// no unmodelled flow event disturbed ([`InferenceResult::decided_member_reads`],
    /// the alias-expansion slice of ).
    ///
    /// The two facts feed the same question — "could the reference's type here
    /// be narrower than the type this stage related?" — so the declared-union
    /// guard reads one predicate. A read for which neither holds keeps the
    /// guard, which is silence rather than a guessed report.
    fn decided_read(&self, index: usize, id: ExprId) -> bool {
        self.narrowed_read(index, id)
            || self.results[index]
                .decided_member_reads
                .get(id.index())
                .copied()
                .unwrap_or(false)
    }

    /// The declaration annotation the read at `id` spelled, when the read
    /// still observes the binding's declared type (see
    /// [`InferenceResult::declared_reads`]). Interning loses a union's
    /// declaration order, so a faithful message renders through this instead.
    ///
    /// The declared type is compared with `source` — the type the relation is
    /// actually checked over — by identity, so a read the flow query narrowed
    /// to one member (`null`, `string`) keeps the member's own rendering and
    /// only an un-narrowed union read uses the declaration's order.
    fn read_declaration(&self, index: usize, id: ExprId, source: TyId) -> Option<Annotation> {
        let pattern = self.results[index]
            .declared_reads
            .get(id.index())
            .copied()
            .flatten()?;
        if self.pattern_ty(index, pattern) != Some(source) {
            return None;
        }
        let Pat::Bind {
            ty: Some(type_ref), ..
        } = self.def(index).body.patterns.get(pattern.index())?
        else {
            return None;
        };
        // The written annotation has to be the relation's source *as a type*,
        // not merely the pattern the read declared. An optional `?` parameter
        // spells `number` while its binding's type is `number | undefined`
        // and rendering the declaration there would print
        // `number` for a relation that is over the union; only an annotation
        // that really denotes the source may stand in for its member order.
        if crate::analysis::infer::type_ref_ty(self.map, index, *type_ref, self.types) != source {
            return None;
        }
        Some(Annotation {
            owner: index,
            type_ref: *type_ref,
        })
    }

    /// The definite-assignment rule: one report per read
    /// the inference walk marked, anchored on the read expression itself.
    ///
    /// Three source-level exemptions the type stage cannot see are applied
    /// here, each on the declaration or the read the mark names:
    ///
    /// * a **definite assignment assertion** on the declaration (`let x!: T`)
    ///   is silence in the reference, and the HIR records no flag for it, so
    ///   the declaration's own text is read: a `!` immediately after the name;
    /// * a **non-null assertion** around the read (`x!`) is the reference's
    ///   `NonNullExpression` parent, which takes the read out of the
    ///   uninitialized-variable case; the lowering spells both `(x)` and `x!`
    ///   as one `Expr::Paren`, so the parenthesis that is not one is the one
    ///   whose text ends with the `!`;
    /// * an **ambient** declaration (`declare let x: number`) starts
    ///   initialized in the reference. The ItemTree keeps no flag either, so a
    ///   top-level item whose modifiers contain `declare` registers its name.
    ///
    /// A read only ever gets here when the flow walk proved that some reachable
    /// path leaves the binding unassigned; these three narrow that answer to
    /// the states the reference itself exempts.
    fn check_definite_assignment(&self, out: &mut Vec<Diagnostic>) {
        // The two exemption scans below read every item's signature and every
        // def's expression ranges, so a file the flow walk marked nowhere — the
        // common case — must leave before either runs.
        if self
            .results
            .iter()
            .all(|result| result.unassigned_reads.iter().all(Option::is_none))
        {
            return;
        }
        let asserted = self.ambient_declarations();
        let non_null = self.non_null_spans();
        for index in 0..self.map.def_count() {
            let marks = &self.results[index].unassigned_reads;
            if marks.iter().all(Option::is_none) {
                continue;
            }
            for (position, declaration) in marks.iter().enumerate() {
                let Some(declaration) = declaration else {
                    continue;
                };
                if asserted.contains(declaration) || self.declaration_asserted(*declaration) {
                    continue;
                }
                let id = ExprId::from_index(position);
                let Some(Expr::Name(name)) = self.expr(index, id) else {
                    continue;
                };
                let Some(range) = self.expr_range(index, id) else {
                    continue;
                };
                if non_null.iter().any(|span| span.contains_range(range)) {
                    continue;
                }
                out.push(Diagnostic::new(
                    DiagnosticCode::TypeVariableUsedBeforeAssigned,
                    Severity::Error,
                    range,
                    format!("Variable '{name}' is used before being assigned."),
                ));
            }
        }
    }

    /// Whether a declaration's own source wrote the definite assignment
    /// assertion `!` right after the binding name, which the
    /// reference reads as "this binding is assigned from here on".
    fn declaration_asserted(&self, declaration: TextRange) -> bool {
        let Some(rest) = self.source.get(declaration.end().into()..) else {
            return false;
        };
        rest.trim_start_matches([' ', '\t']).starts_with('!')
    }

    /// The byte spans of the file's **non-null assertions**: the
    /// `Expr::Paren` nodes the lowering produced from a `NonNullExpression`,
    /// told apart from a written `( … )` by their own text.
    fn non_null_spans(&self) -> Vec<TextRange> {
        let mut spans = Vec::new();
        for index in 0..self.map.def_count() {
            let def = self.def(index);
            for range in def.source_map.expr_ranges() {
                let Some(text) = self
                    .source
                    .get(usize::from(range.start())..usize::from(range.end()))
                else {
                    continue;
                };
                if text.ends_with('!') && !text.starts_with('(') {
                    spans.push(*range);
                }
            }
        }
        spans
    }

    /// The name ranges of the file's **ambient** top-level declarations (issue
    /// an item whose **modifier list** spells `declare` starts
    /// initialized in the reference, so no read of it is an
    /// uninitialized-variable read.
    ///
    /// The fact is read from the item's own normalized token stream
    /// ([`ItemEntry::signature`], the declaration's tokens joined with single
    /// spaces), not from the statement's raw text: the `declare` modifier is
    /// the word that precedes the declaration's own `let`/`const`/`var`, while
    /// a declarator *named* `declare` sits after that keyword
    /// (`let declare, x: number;`) and is no modifier at all. The text search
    /// this replaces read the whole statement and therefore silenced every
    /// later declarator of such a statement.
    fn ambient_declarations(&self) -> Vec<TextRange> {
        let mut ranges = Vec::new();
        for item in &self.map.tree().items {
            let Some(signature) = item.signature.as_deref() else {
                continue;
            };
            let mut ambient = false;
            for word in signature.split_whitespace() {
                match word {
                    "declare" => ambient = true,
                    "let" | "const" | "var" => break,
                    _ => {}
                }
            }
            if ambient {
                ranges.push(item.name_range);
            }
        }
        ranges
    }

    fn pattern_ty(&self, index: usize, id: PatId) -> Option<TyId> {
        self.results[index].pattern_tys.get(id.index()).copied()
    }

    fn pattern_range(&self, index: usize, id: PatId) -> Option<TextRange> {
        self.def(index).source_map.pat_range(id)
    }

    fn type_ref(&self, index: usize, id: TypeRefId) -> Option<&TypeRef> {
        self.def(index).body.type_refs.get(id.index())
    }

    /// Check one def. Declarator defs own a single initializer relation;
    /// every other def is walked from its body root with the def's declared
    /// return type as the `return` target.
    fn check_def(&self, index: usize, out: &mut Vec<Diagnostic>) {
        let def = self.def(index);
        if let Some(declarator) = def.body.declarator.as_ref() {
            self.check_declarator(index, declarator, 0, out);
            return;
        }
        let ret = self.return_tys[index].map(|ty| Expected {
            ty,
            annotation: def.body.ret.map(|type_ref| Annotation {
                owner: index,
                type_ref,
            }),
            missing_anchor: None,
        });
        // The missing-ending-return family (TS 2534 / TS 2366 / TS 2355): the
        // def's own body with the def's own return annotation. A nested callable
        // is reached through the walk below, which hands it to `check_callable`
        // instead. A bodyless signature — `declare function f(): number;`, a
        // bare overload declaration — lowers to a synthesized empty block:
        // that block is the inference surface's shape (the signature's
        // function-type binding, its overload candidates), not a body the
        // source wrote, and the rule never accuses an unwritten body. The
        // distinction reads the one syntax fact that already separates an
        // implementation from a signature for overload selection —
        // `Item::body_range`, recorded exactly when the braces were written
        // (`crate::analysis::infer`'s module overload-group rule) — so both
        // answers ask the same body question of the same source. The
        // annotation's expanded reading is computed inside the rule itself
        // (see [`return_annotation_ty`]), with the def's own type parameters
        // as the scope its annotation was written in.
        if let (Some(annotation), Some(root)) = (def.body.ret, def.body.root_expr)
            && self.body_written(def)
        {
            let type_params = def.body.type_params.clone();
            self.check_ending_return(
                index,
                annotation,
                root,
                &type_params,
                def.body.is_generator,
                out,
            );
        }
        if let Some(root) = def.body.root_expr {
            self.walk(
                index,
                root,
                Targets {
                    expected: None,
                    ret,
                },
                0,
                out,
            );
        }
    }

    /// Whether a def's body was **written** in source, as opposed to
    /// synthesized by the lowering for a bodyless signature declaration.
    ///
    /// Only a module-level declaration can be bodyless here: a class-member
    /// def is lowered only when its body carries statements (a member
    /// signature lowers no def at all), and the module body owns no return
    /// annotation the missing-return family could read.
    fn body_written(&self, def: &DefWithBody) -> bool {
        match def.owner {
            BodyOwner::Declaration(local) => self
                .map
                .tree()
                .get(local)
                .is_some_and(|item| item.body_range.is_some()),
            BodyOwner::ClassMember { .. } | BodyOwner::Module => true,
        }
    }

    /// An annotated declarator's initializer relation: contextual checks
    /// (elements, properties, arrow body) first, the whole-initializer
    /// fallback only when they stay silent — the reference reports the
    /// innermost failing expression, not both.
    fn check_declarator(
        &self,
        index: usize,
        declarator: &Declarator,
        depth: usize,
        out: &mut Vec<Diagnostic>,
    ) {
        let Some(initializer) = declarator.initializer else {
            return;
        };
        let target = declarator.type_ref.and_then(|type_ref| {
            let ty = self.pattern_ty(index, declarator.pattern)?;
            Some(Expected {
                ty,
                annotation: Some(Annotation {
                    owner: index,
                    type_ref,
                }),
                missing_anchor: self.pattern_range(index, declarator.pattern),
            })
        });
        match target {
            Some(target) => {
                if self.walk(
                    index,
                    initializer,
                    Targets {
                        expected: Some(target),
                        ret: None,
                    },
                    depth + 1,
                    out,
                ) == Outcome::Unchecked
                {
                    let anchor = self.pattern_range(index, declarator.pattern);
                    self.check_whole(index, initializer, target, anchor, out);
                }
            }
            None => {
                self.walk(index, initializer, Targets::default(), depth + 1, out);
            }
        }
    }
}
