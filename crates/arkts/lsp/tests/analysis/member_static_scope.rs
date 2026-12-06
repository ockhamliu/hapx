//! `R0-MEMBER-THIS-STATIC-SCOPE`: a `static` member and an instance member of
//! one name are two symbols, and every receiver form resolves to the side it
//! reads.
//!
//! # Reference evidence
//!
//! Every expectation below is the DevEco-customized TypeScript 4.9.5 answer,
//! measured with a read-only `ts.LanguageService` driver over these exact
//! fixtures (one program per case, `getScriptKind -> ts.ScriptKind.ETS`). The
//! two installed builds agree on every shape, so the sets quoted here are the
//! reference's on either:
//!
//! ```text
//! PAIR        static  [0@1:9,  3@4:28, 4@7:12]
//!             instance [1@2:2, 2@3:22, 5@8:18, 6@9:12]
//! FIELDS      static  [0@1:9,  3@4:28, 4@6:12]
//!             instance [1@2:2, 2@3:22, 5@7:18]
//! STATIC_BLOCK instance [0@1:2]          static [1@2:9, 2@3:16, 3@4:32]
//! FIELD_INIT  instance [0@1:2, 3@4:11]   static [1@2:9, 2@3:18]
//! GETTER_PAIR static  [0@1:13, 3@4:28]   instance [1@2:6, 2@3:22]
//! STRING_KEY  static  [0@1:9,  2@4:13]   instance [1@2:2, 3@5:19]
//! BARE        static-decl [0@1:9]        instance-decl [1@2:2]
//!             and **both bare-name carets answer `canRename: false`**
//!             (`2662 Cannot find name 'm'`) — the reference never reads a bare
//!             name as a member.
//! UNION       static [0@1:9]             instance [1@2:2, 2@5:13]
//!             (`x: Un | null`, `x!.make()` joins the instance member)
//! ONLY_INSTANCE_IN_STATIC_BLOCK  instance-decl [1@2:2]; the
//!             `static { this.run(); }` caret is `canRename: false` (`2339`).
//! ONLY_STATIC_INSTANCE_METHOD_THIS  static-decl [0@1:9]; the instance
//!             method's `this.run()` caret is `canRename: false` (`2576`).
//! PAIR-emoji  static [0@1:9, 2@5:16]     instance [1@2:2, 3@6:22]
//!             — UTF-16 columns, the emoji counted as two units.
//! ```
//!
//! # The rule these pins lock
//!
//! A receiver proof answers **which body** *and* **which side** of it a
//! spelling reads: `this` inside a `static { … }` block, a static field
//! initializer or a static member body reads the static side, `this` inside any
//! other member body the instance side, `C.m`/`ns.C.m`/`C['m']` the static
//! side, and `new C().m`, `c.m` (`c: C`) and `{ m } = new C()` the instance
//! side. A token proved to read the other side names the same-named member of
//! that side — a different symbol — so it is **excluded**: never merged, and
//! never refused for. A spelling whose receiver the layer cannot place fails
//! closed: the rename refuses rather than leaving a same-named access stale.
//!
//! # Deliberate divergences from the reference (measured, not guessed)
//!
//! * **bare member names.** The reference resolves no bare `m` to a member
//!   (`Cannot find name`, `canRename: false`), while this layer answers a bare
//!   name through its document-symbol fallback, made **side-aware**: a bare
//!   `m()` inside a member body follows that body's staticness instead of
//!   joining whichever same-named member the document declares first.
//! * **heritage, `typeof` aliases and `InstanceType`.** The reference follows
//!   the heritage clause and expands the alias; this layer refuses the rename —
//!   a miss, never a wrong or partial edit.
//! * **`this.constructor`.** The reference reads it as `Function` and refuses
//!   the token; this layer places it on the enclosing member's side. That
//!   defect is pinned below.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::definition::{definition, definitions};
use arkts_lsp::features::document_symbol::document_symbols;
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{prepare_rename, rename, rename_requires_complete_project};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::answers::apply_edits;
use arkts_lsp_test_support::answers::ranges_of as edits_of;
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::coords::position_at;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::coords::range_of;
use arkts_lsp_test_support::snapshot::snapshot_for;

const URI: &str = "file:///workspace/project/entry/src/main/ets/pages/Index.ets";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "member-static-scope".to_string(),
    })
}

/// One open document at `uri` (the language mode follows the extension).
fn snapshot_for_at(uri: &str, source: &str) -> AnalysisSnapshot {
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::new(uri, 1, source));
    host.snapshot()
}

/// The same document after the production preload: an open document is the
/// module-less project's one check target, so the table is complete — the state
/// an `export`ed body's member needs.
fn preloaded_snapshot_for(source: &str) -> AnalysisSnapshot {
    let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
    host.open(Document::new(URI, 1, source));
    host.preload_project();
    assert!(host.project_inputs_complete());
    host.snapshot()
}

// ---------------------------------------------------------------- positions

/// The ranges a rename from the caret on `needle` rewrites, ascending.
fn rename_ranges_at(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    source: &str,
    position: lsp_types::Position,
) -> Vec<lsp_types::Range> {
    let Some(edit) = rename(snapshot, uri, position, "renamed").expect("valid new name") else {
        return Vec::new();
    };
    let mut ranges: Vec<lsp_types::Range> = edit
        .changes
        .expect("changes are keyed per document")
        .into_values()
        .flatten()
        .map(|edit| edit.range)
        .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    let _ = source;
    ranges
}

fn rename_ranges(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Range> {
    rename_ranges_at(
        snapshot,
        URI,
        source,
        position_of(source, needle, occurrence),
    )
}

/// Whether the rename request answers **no edit at all** — a refusal, `null`,
/// or an empty change map. A refusal is the fail-closed answer for a receiver
/// the layer cannot place, so it counts as "no edit" here.
fn rename_answers_no_edit(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> bool {
    match rename(snapshot, uri, position, "renamed") {
        Ok(None) | Err(_) => true,
        Ok(Some(edit)) => edit
            .changes
            .map(|changes| changes.values().all(Vec::is_empty))
            .unwrap_or(true),
    }
}

/// The rewrite `rename` answers, as `(range, new_text)` pairs in ascending
/// range order.
fn rename_edits(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
    new_name: &str,
) -> Vec<(lsp_types::Range, String)> {
    let Some(edit) = rename(
        snapshot,
        URI,
        position_of(source, needle, occurrence),
        new_name,
    )
    .expect("valid new name") else {
        return Vec::new();
    };
    let mut edits: Vec<(lsp_types::Range, String)> = edit
        .changes
        .expect("changes are keyed per document")
        .into_values()
        .flatten()
        .map(|edit| (edit.range, edit.new_text))
        .collect();
    edits.sort_by_key(|(range, _)| (range.start.line, range.start.character));
    edits
}

/// The document the rename from `needle#occurrence` produces.
fn applied_rename(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
    new_name: &str,
) -> String {
    let edits = rename_edits(snapshot, source, needle, occurrence, new_name);
    apply_edits(source, &edits)
}

fn reference_ranges(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Range> {
    let mut ranges: Vec<lsp_types::Range> =
        references(snapshot, URI, position_of(source, needle, occurrence), true)
            .into_iter()
            .map(|found| found.range)
            .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    ranges
}

fn definition_at(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Option<lsp_types::Location> {
    definition(snapshot, URI, position_of(source, needle, occurrence))
}

// ------------------------------------------------------------------ fixtures

/// A `static` method and an instance method of one name, with every use form
/// the reference measured. Occurrences of `m`: the static declaration,
/// the instance declaration, `this.m` in the instance method,
/// `this.m` in the static method, `C.m`, `new C.m`, `c.m`.
const PAIR: &str = concat!(
    "class C {\n",
    "  static m() { return 1; }\n",
    "  m() { return 2; }\n",
    "  run() { return this.m(); }\n",
    "  static go() { return this.m(); }\n",
    "}\n",
    "const c = new C();\n",
    "const a = C.m();\n",
    "const b = new C().m();\n",
    "const d = c.m();\n",
);

/// The two sides of a **field** pair. Occurrences of `v`: static field,
/// instance field, `this.v` in the instance method, `this.v` in the
/// static method, `C.v`, `new C.v`.
const FIELDS: &str = concat!(
    "class C {\n",
    "  static v = 1;\n",
    "  v = 2;\n",
    "  run() { return this.v; }\n",
    "  static go() { return this.v; }\n",
    "}\n",
    "const a = C.v;\n",
    "const b = new C().v;\n",
);

/// The `static { … }` block, an arrow inside it included. Occurrences of `m`:
///  the instance declaration, the static declaration, `this.m` in the
/// block, `this.m` in the arrow.
const STATIC_BLOCK: &str = concat!(
    "class C {\n",
    "  m() { return 1; }\n",
    "  static m() { return 2; }\n",
    "  static { this.m(); }\n",
    "  static { const f = () => this.m(); f(); }\n",
    "}\n",
);

/// The two field-initializer sides. Occurrences of `m`: instance
/// declaration, static declaration, `this.m` in the static
/// initializer, `this.m` in the instance initializer.
const FIELD_INITIALIZERS: &str = concat!(
    "class C {\n",
    "  m() { return 1; }\n",
    "  static m() { return 2; }\n",
    "  static x = this.m();\n",
    "  y = this.m();\n",
    "}\n",
);

/// A static accessor pair. Occurrences of `m`: static getter, instance
/// getter, `this.m` in the instance method, `this.m` in the static
/// method.
const GETTER_PAIR: &str = concat!(
    "class C {\n",
    "  static get m() { return 1; }\n",
    "  get m() { return 2; }\n",
    "  run() { return this.m; }\n",
    "  static go() { return this.m; }\n",
    "}\n",
);

/// The string-key spellings. Occurrences of `m`: static declaration,
/// instance declaration, `C['m']`, `new C['m']`.
const STRING_KEY: &str = concat!(
    "class C {\n",
    "  static m() { return 1; }\n",
    "  m() { return 2; }\n",
    "}\n",
    "const a = C['m']();\n",
    "const b = new C()['m']();\n",
);

/// The bare-name shape (see the module's divergence note). Occurrences of `m`:
///  static declaration, instance declaration, `m` inside the instance
/// method, `m` inside the static method.
const BARE: &str = concat!(
    "class C {\n",
    "  static m() { return 1; }\n",
    "  m() { return 2; }\n",
    "  run() { return m(); }\n",
    "  static go() { return m(); }\n",
    "}\n",
);

/// Receivers this layer cannot place beside a name declared on both sides.
/// Occurrences of `m`: static declaration, instance declaration,
/// `x!.m` (`x: C | null`), `o.m` (`o: any`).
const UNPROVABLE: &str = concat!(
    "class C {\n",
    "  static m() { return 1; }\n",
    "  m() { return 2; }\n",
    "}\n",
    "export function f(x: C | null) { return x!.m(); }\n",
    "export function g(o: any) { return o.m(); }\n",
);

/// A class **expression**: the named pair on an anonymous class. Occurrences of
/// `make`: static declaration, instance declaration, `Expr.make`,
///  `new Expr.make`.
const CLASS_EXPR: &str = concat!(
    "const Expr = class {\n",
    "  static make() { return 1; }\n",
    "  make() { return 2; }\n",
    "};\n",
    "const a = Expr.make();\n",
    "const b = new Expr().make();\n",
);

/// A **static getter** beside an **instance setter** of one name: two symbols
/// across the accessor kind too. Occurrences of `make`: static getter,
/// instance setter, `this.make` in the instance method, `this.make` in
/// the static method.
const GETTER_SETTER: &str = concat!(
    "class Gs {\n",
    "  static get make() { return 1; }\n",
    "  set make(v: number) {}\n",
    "  read() { return this.make; }\n",
    "  static build() { return this.make; }\n",
    "}\n",
);

/// A subclass whose own class declares the name **static** only, so its
/// instance `this.make` names no member. Occurrences of `make`: static
/// declaration, `this.make` in the instance method.
const SUBCLASS_STATIC_ONLY: &str = concat!(
    "class Base3 { }\n",
    "class Sub3 extends Base3 {\n",
    "  static make() { return 1; }\n",
    "  run() { return this.make(); }\n",
    "}\n",
);

/// The mirror: the name is instance-only, so the static `this.make()` names no
/// member. Occurrences of `make`: instance declaration, `this.make` in
/// the static method.
const SUBCLASS_INSTANCE_ONLY: &str = concat!(
    "class Base4 { }\n",
    "class Sub4 extends Base4 {\n",
    "  make() { return 1; }\n",
    "  static build() { return this.make(); }\n",
    "}\n",
);

/// `this` inside an **object-literal method** in a static field initializer is
/// the literal's own receiver, not the class's. Occurrences of `make`:
/// static declaration, instance declaration, `this.make` in the
/// literal's method.
const OBJECT_LITERAL_METHOD_IN_STATIC_INIT: &str = concat!(
    "class Ol {\n",
    "  static make() { return 1; }\n",
    "  make() { return 2; }\n",
    "  static x = { f() { return this.make(); } };\n",
    "}\n",
);

/// `new As().make()` where the class declares the name **static** only.
/// Occurrences of `make`: static declaration, the constructor access.
const NEW_ON_STATIC_ONLY: &str = concat!(
    "class As { static make() { return 1; } }\n",
    "const a = new As().make();\n",
);

/// `Bs.make()` where the class declares the name **instance** only.
/// Occurrences of `make`: instance declaration, the class-object access.
const STATIC_ACCESS_ON_INSTANCE_ONLY: &str = concat!(
    "class Bs { make() { return 1; } }\n",
    "const a = Bs.make();\n",
);

/// A bare `make()` in **another** class's member body names no member of the
/// class that owns the pair. Occurrences of `make`: `Owning`'s static
/// declaration, its instance declaration, the bare call in `User.go`,
///  the bare call in `User.build`.
const BARE_NAME_IN_ANOTHER_CLASS: &str = concat!(
    "class Owning {\n",
    "  static make() { return 1; }\n",
    "  make() { return 2; }\n",
    "}\n",
    "class User {\n",
    "  go() { return make(); }\n",
    "  static build() { return make(); }\n",
    "}\n",
);

/// A **nullish union** receiver: `x!.make()` narrows `Un | null` to `Un`, so it
/// joins the instance member. Occurrences of `make`: static declaration,
/// instance declaration, `x!.make`.
const UNION_NULL: &str = concat!(
    "class Un {\n",
    "  static make() { return 1; }\n",
    "  make() { return 2; }\n",
    "}\n",
    "declare const x: Un | null;\n",
    "const u = x!.make();\n",
);

/// The heritage pair: `SubH`'s `this` carries the base's **side** with it.
/// Occurrences of `make`: `BaseH`'s static declaration, its instance
/// declaration, `this.make` in the instance method, `this.make` in
/// the static method.
const HERITAGE_SUB: &str = concat!(
    "class BaseH {\n",
    "  static make() { return 1; }\n",
    "  make() { return 2; }\n",
    "}\n",
    "class SubH extends BaseH {\n",
    "  go() { return this.make(); }\n",
    "  static build() { return this.make(); }\n",
    "}\n",
);

/// The base declares the name **static** only, so only the subclass's static
/// `this.make` joins it. Occurrences of `make`: static declaration,
/// `this.make` in the instance method, `this.make` in the static method.
const HERITAGE_STATIC_ONLY: &str = concat!(
    "class Base5 { static make() { return 1; } }\n",
    "class Sub5 extends Base5 {\n",
    "  run() { return this.make(); }\n",
    "  static build() { return this.make(); }\n",
    "}\n",
);

/// The mirror: the base declares the name **instance** only, so only the
/// subclass's instance `this.make` joins it. Occurrences of `make`:
/// instance declaration, `this.make` in the static method,
/// `this.make()` in the instance method.
const HERITAGE_INSTANCE_ONLY: &str = concat!(
    "class Base6 { make() { return 1; } }\n",
    "class Sub6 extends Base6 {\n",
    "  static build() { return this.make(); }\n",
    "  run() { return this.make(); }\n",
    "}\n",
);

/// A receiver that provably names **another** type body: each class's rename
/// keeps its own access and swallows the other's. Occurrences of `make`:
/// `Left`'s static declaration, `Right`'s instance declaration,
/// `Left.make`, `new Right.make`.
const UNRELATED_CLASSES: &str = concat!(
    "class Left { static make() { return 1; } }\n",
    "class Right { make() { return 2; } }\n",
    "const a = Left.make();\n",
    "const b = new Right().make();\n",
);

/// A parameter of type `any` **shadowing** the class name, so the receiver's
/// type body is unreadable. Occurrences of `make`: static declaration,
/// instance declaration, `Shadow.make`.
const SHADOWED_CLASS_NAME: &str = concat!(
    "class Shadow { static make() { return 1; } make() { return 2; } }\n",
    "function f(Shadow: any) { return Shadow.make(); }\n",
);

/// Parenthesized `new`, which the receiver walk does not read through.
/// Occurrences of `make`: static declaration, instance declaration,
/// `new (Np).make`, `(new Np).make`.
const PARENTHESIZED_NEW: &str = concat!(
    "class Np {\n",
    "  static make() { return 1; }\n",
    "  make() { return 2; }\n",
    "}\n",
    "const a = new (Np)().make();\n",
    "const b = (new Np()).make();\n",
);

/// `InstanceType<typeof It>` is a utility-type application this layer does not
/// expand. Occurrences of `make`: static declaration, instance
/// declaration, `x.make`.
const INSTANCE_TYPE: &str = concat!(
    "class It {\n",
    "  static make() { return 1; }\n",
    "  make() { return 2; }\n",
    "}\n",
    "declare const x: InstanceType<typeof It>;\n",
    "const u = x.make();\n",
);

/// Computed-key declarations, whose name the member walk does not read.
/// Occurrences of `make`: static declaration, instance declaration,
/// `Comp['make']`, `new Comp['make']`.
const COMPUTED_KEY: &str = concat!(
    "class Comp {\n",
    "  static ['make']() { return 1; }\n",
    "  ['make']() { return 2; }\n",
    "}\n",
    "const a = Comp['make']();\n",
    "const b = new Comp()['make']();\n",
);

/// An emoji and CJK text on the **same line** as each use, so the column is
/// the UTF-16 unit count. Occurrences of `run`: static declaration,
/// instance declaration, the emoji-line static use, the CJK-line static
/// use, `new Box.run`.
const WIDE_TEXT: &str = concat!(
    "class Box {\n",
    "  static run() {}\n",
    "  run() {}\n",
    "}\n",
    "const a = \"\u{1F600}\u{1F600}\" + Box.run();\n",
    "const b = \"\u{4e2d}\u{6587}\u{4e2d}\u{6587}\" + Box.run();\n",
    "const c = new Box().run();\n",
);

/// The same pair with CRLF line endings, which the coordinate map must treat
/// as one line break. Occurrences of `run`: static declaration, instance
/// declaration, `Box.run`, `new Box.run`.
const CRLF: &str = "class Box {\r\n  static run() {}\r\n  run() {}\r\n}\r\nconst a = Box.run();\r\nconst b = new Box().run();\r\n";

/// A class body that never closes, with a use inside each damaged member body.
/// Occurrences of `run`: static declaration, instance declaration,
/// `this.run` in the truncated static method, `this.run` in the
/// truncated instance method.
const TRUNCATED_BODY: &str = concat!(
    "class Trunc {\n",
    "  static run() { return 1; }\n",
    "  run() { return 2; }\n",
    "  static build() { this.run();\n",
    "  read() { this.run(); }\n",
);

/// The `this.constructor` receiver of the ignored defect pin. Occurrences of
/// `make`: static declaration, instance declaration,
/// `this.constructor.make()`.
const THIS_CONSTRUCTOR_RECEIVER: &str = concat!(
    "class Ctor {\n",
    "  static make() { return 1; }\n",
    "  make() { return 2; }\n",
    "  go() { return this.constructor.make(); }\n",
    "}\n",
);

/// A plain nested `function`'s `this`, the receiver of the ignored defect pin.
/// Occurrences of `make`: static declaration, instance declaration,
/// `this.make` in the nested function of the static method, `this.make`
/// in the nested function of the instance method.
const PLAIN_FUNCTION_THIS: &str = concat!(
    "class Fn {\n",
    "  static make() { return 1; }\n",
    "  make() { return 2; }\n",
    "  static go() { function f() { return this.make(); } return f(); }\n",
    "  run() { function f() { return this.make(); } return f(); }\n",
    "}\n",
);

// ---------------------------------------------------------------------- pins

/// A `static` method and an instance method of one name are two symbols: the
/// static caret answers `{0, 3, 4}`, the instance caret `{1, 2, 5, 6}`, and
/// each use caret answers its own side's set.
#[test]
fn a_static_member_and_an_instance_member_are_two_symbols() {
    let snapshot = snapshot_for(project(), URI, PAIR);
    let static_set = edits_of(PAIR, "m", &[0, 3, 4]);
    let instance_set = edits_of(PAIR, "m", &[1, 2, 5, 6]);
    for (occurrence, expected, why) in [
        (0, &static_set, "the static declaration"),
        (3, &static_set, "`this.m()` in the static method"),
        (4, &static_set, "`C.m()`"),
        (1, &instance_set, "the instance declaration"),
        (2, &instance_set, "`this.m()` in the instance method"),
        (5, &instance_set, "`new C().m()`"),
        (6, &instance_set, "`c.m()`"),
    ] {
        assert_eq!(
            rename_ranges(&snapshot, PAIR, "m", occurrence),
            *expected,
            "caret on occurrence #{occurrence}: {why}"
        );
    }
}

/// The two sets applied: each rename rewrites exactly its own side, so the
/// resulting text keeps the other side's name — no reference error, no stale
/// spelling.
#[test]
fn the_static_and_instance_renames_apply_to_disjoint_text() {
    let snapshot = snapshot_for(project(), URI, PAIR);
    let static_applied = applied_rename(&snapshot, PAIR, "m", 0, "srun");
    assert_eq!(
        static_applied,
        concat!(
            "class C {\n",
            "  static srun() { return 1; }\n",
            "  m() { return 2; }\n",
            "  run() { return this.m(); }\n",
            "  static go() { return this.srun(); }\n",
            "}\n",
            "const c = new C();\n",
            "const a = C.srun();\n",
            "const b = new C().m();\n",
            "const d = c.m();\n",
        ),
        "the static rename leaves every instance spelling alone"
    );
    let instance_applied = applied_rename(&snapshot, PAIR, "m", 1, "irun");
    assert_eq!(
        instance_applied,
        concat!(
            "class C {\n",
            "  static m() { return 1; }\n",
            "  irun() { return 2; }\n",
            "  run() { return this.irun(); }\n",
            "  static go() { return this.m(); }\n",
            "}\n",
            "const c = new C();\n",
            "const a = C.m();\n",
            "const b = new C().irun();\n",
            "const d = c.irun();\n",
        ),
        "the instance rename leaves every static spelling alone"
    );
}

/// `definition`, `references`, `document_highlight` and `document_symbols`
/// agree with the edit sets: a use caret names its own side's declaration, the
/// placeholder is the caret's own token, and the outline keeps both
/// declarations.
#[test]
fn a_use_caret_answers_its_own_sides_declaration() {
    let snapshot = snapshot_for(project(), URI, PAIR);
    for (occurrence, declaration, why) in [
        (3, 0, "`this.m()` in the static method"),
        (4, 0, "`C.m()`"),
        (2, 1, "`this.m()` in the instance method"),
        (5, 1, "`new C().m()`"),
        (6, 1, "`c.m()`"),
    ] {
        assert_eq!(
            definition_at(&snapshot, PAIR, "m", occurrence),
            Some(lsp_types::Location {
                uri: URI.parse().expect("valid URI"),
                range: range_of(PAIR, "m", declaration),
            }),
            "{why} navigates to its own side's declaration"
        );
        assert_eq!(
            prepare_rename(&snapshot, URI, position_of(PAIR, "m", occurrence)),
            Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
                range: range_of(PAIR, "m", occurrence),
                placeholder: "m".to_string(),
            }),
            "{why} is offered with its own token as the placeholder"
        );
        assert_eq!(
            reference_ranges(&snapshot, PAIR, "m", occurrence),
            rename_ranges(&snapshot, PAIR, "m", occurrence),
            "{why} reports the same set the rename rewrites"
        );
    }
    // The static method's `this.m()` is *not* a reference of the instance
    // member: the two declaration carets answer disjoint sets.
    assert_eq!(
        reference_ranges(&snapshot, PAIR, "m", 0),
        edits_of(PAIR, "m", &[0, 3, 4]),
    );
    assert_eq!(
        reference_ranges(&snapshot, PAIR, "m", 1),
        edits_of(PAIR, "m", &[1, 2, 5, 6]),
    );
    // The plural form answers the same single declaration.
    assert_eq!(
        definitions(&snapshot, URI, position_of(PAIR, "m", 5))
            .into_iter()
            .map(|location| location.range)
            .collect::<Vec<_>>(),
        vec![range_of(PAIR, "m", 1)],
        "`new C().m()` defines at the instance declaration alone"
    );
    // The highlight is the caret's own side's in-file set.
    for (occurrence, expected) in [
        (3, edits_of(PAIR, "m", &[0, 3, 4])),
        (2, edits_of(PAIR, "m", &[1, 2, 5, 6])),
    ] {
        let mut highlighted: Vec<lsp_types::Range> =
            document_highlight(&snapshot, URI, position_of(PAIR, "m", occurrence))
                .into_iter()
                .map(|highlight| highlight.range)
                .collect();
        highlighted.sort_by_key(|range| (range.start.line, range.start.character));
        assert_eq!(
            highlighted, expected,
            "caret #{occurrence}: the highlight is its own side's in-file set"
        );
    }
    // The outline holds both declarations, in source order.
    let symbols = document_symbols(&snapshot, URI).expect("the document has symbols");
    let class = symbols
        .iter()
        .find(|symbol| symbol.name == "C")
        .expect("the class is outlined");
    let children = class.children.as_ref().expect("the class has children");
    let names: Vec<&str> = children.iter().map(|child| child.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["m", "m", "run", "go"],
        "both `m` symbols are outlined"
    );
    assert_eq!(
        children[0].range.start,
        lsp_types::Position {
            line: 1,
            character: 2
        },
        "the static element's own head"
    );
    assert_eq!(
        children[1].range.start,
        lsp_types::Position {
            line: 2,
            character: 2
        },
        "the instance declaration"
    );
}

/// The field pair: the static field answers `{0, 3, 4}`, the instance one
/// `{1, 2, 5}`.
#[test]
fn a_static_field_and_an_instance_field_are_two_symbols() {
    let snapshot = snapshot_for(project(), URI, FIELDS);
    let static_set = edits_of(FIELDS, "v", &[0, 3, 4]);
    let instance_set = edits_of(FIELDS, "v", &[1, 2, 5]);
    for (occurrence, expected, why) in [
        (0, &static_set, "the static field"),
        (3, &static_set, "`this.v` in the static method"),
        (4, &static_set, "`C.v`"),
        (1, &instance_set, "the instance field"),
        (2, &instance_set, "`this.v` in the instance method"),
        (5, &instance_set, "`new C().v`"),
    ] {
        assert_eq!(
            rename_ranges(&snapshot, FIELDS, "v", occurrence),
            *expected,
            "caret on occurrence #{occurrence}: {why}"
        );
    }
}

/// `this` inside a `static { … }` block — an arrow in it included — is the
/// class's own receiver, so those tokens are the **static** member's uses and
/// the instance member's set is its declaration alone.
#[test]
fn this_in_a_static_block_reads_the_static_member() {
    let snapshot = snapshot_for(project(), URI, STATIC_BLOCK);
    assert_eq!(
        rename_ranges(&snapshot, STATIC_BLOCK, "m", 0),
        edits_of(STATIC_BLOCK, "m", &[0]),
        "the instance declaration alone"
    );
    for occurrence in [1, 2, 3] {
        assert_eq!(
            rename_ranges(&snapshot, STATIC_BLOCK, "m", occurrence),
            edits_of(STATIC_BLOCK, "m", &[1, 2, 3]),
            "occurrence #{occurrence} anchors the static set"
        );
    }
    assert_eq!(
        applied_rename(&snapshot, STATIC_BLOCK, "m", 0, "gone"),
        concat!(
            "class C {\n",
            "  gone() { return 1; }\n",
            "  static m() { return 2; }\n",
            "  static { this.m(); }\n",
            "  static { const f = () => this.m(); f(); }\n",
            "}\n",
        ),
        "renaming the instance member leaves the static block untouched"
    );
    assert_eq!(
        applied_rename(&snapshot, STATIC_BLOCK, "m", 1, "swap"),
        concat!(
            "class C {\n",
            "  m() { return 1; }\n",
            "  static swap() { return 2; }\n",
            "  static { this.swap(); }\n",
            "  static { const f = () => this.swap(); f(); }\n",
            "}\n",
        ),
        "renaming the static member rewrites both block tokens"
    );
}

/// `this` in a **static field initializer** is the class's own receiver; `this`
/// in an instance field initializer is the instance's.
#[test]
fn this_in_a_field_initializer_follows_the_fields_staticness() {
    let snapshot = snapshot_for(project(), URI, FIELD_INITIALIZERS);
    let static_set = edits_of(FIELD_INITIALIZERS, "m", &[1, 2]);
    let instance_set = edits_of(FIELD_INITIALIZERS, "m", &[0, 3]);
    for (occurrence, expected, why) in [
        (1, &static_set, "the static declaration"),
        (2, &static_set, "`this.m()` in the static initializer"),
        (0, &instance_set, "the instance declaration"),
        (3, &instance_set, "`this.m()` in the instance initializer"),
    ] {
        assert_eq!(
            rename_ranges(&snapshot, FIELD_INITIALIZERS, "m", occurrence),
            *expected,
            "caret on occurrence #{occurrence}: {why}"
        );
    }
    assert_eq!(
        applied_rename(&snapshot, FIELD_INITIALIZERS, "m", 1, "swap"),
        concat!(
            "class C {\n",
            "  m() { return 1; }\n",
            "  static swap() { return 2; }\n",
            "  static x = this.swap();\n",
            "  y = this.m();\n",
            "}\n",
        ),
        "the static initializer's `this` follows the static side, the instance one does not"
    );
}

/// Static and instance **accessors** separate the same way.
#[test]
fn a_static_accessor_and_an_instance_accessor_are_two_symbols() {
    let snapshot = snapshot_for(project(), URI, GETTER_PAIR);
    let static_set = edits_of(GETTER_PAIR, "m", &[0, 3]);
    let instance_set = edits_of(GETTER_PAIR, "m", &[1, 2]);
    for (occurrence, expected, why) in [
        (0, &static_set, "the static getter"),
        (3, &static_set, "`this.m` in the static method"),
        (1, &instance_set, "the instance getter"),
        (2, &instance_set, "`this.m` in the instance method"),
    ] {
        assert_eq!(
            rename_ranges(&snapshot, GETTER_PAIR, "m", occurrence),
            *expected,
            "caret on occurrence #{occurrence}: {why}"
        );
    }
}

/// A **static getter** and an **instance setter** of one name are two symbols
/// across the accessor kind too.
#[test]
fn a_static_getter_and_an_instance_setter_are_two_symbols() {
    let snapshot = snapshot_for(project(), URI, GETTER_SETTER);
    assert_eq!(
        rename_ranges(&snapshot, GETTER_SETTER, "make", 0),
        edits_of(GETTER_SETTER, "make", &[0, 3]),
        "the static getter and the static method's `this.make`"
    );
    assert_eq!(
        rename_ranges(&snapshot, GETTER_SETTER, "make", 1),
        edits_of(GETTER_SETTER, "make", &[1, 2]),
        "the instance setter and the instance method's `this.make`"
    );
}

/// The string-key spelling follows its receiver's side too, and the caret on
/// the key's **content** anchors that same member.
#[test]
fn a_string_key_access_reads_its_receivers_side() {
    let snapshot = snapshot_for(project(), URI, STRING_KEY);
    let static_set = edits_of(STRING_KEY, "m", &[0, 2]);
    let instance_set = edits_of(STRING_KEY, "m", &[1, 3]);
    assert_eq!(
        rename_ranges(&snapshot, STRING_KEY, "m", 0),
        static_set,
        "the static declaration"
    );
    assert_eq!(
        rename_ranges(&snapshot, STRING_KEY, "m", 1),
        instance_set,
        "the instance declaration"
    );
    // The caret sits on the string's content, not on the declaration token:
    // `C['m']` is the static member, `new C()['m']` the instance one.
    for (occurrence, expected, why) in [
        (2, &static_set, "`C['m']`"),
        (3, &instance_set, "`new C()['m']`"),
    ] {
        let text = STRING_KEY;
        let start = offset_of(text, "m", occurrence);
        assert_eq!(
            prepare_rename(&snapshot, URI, position_at(text, start)),
            Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
                range: range_of(text, "m", occurrence),
                placeholder: "m".to_string(),
            }),
            "{why}: the caret is offered with the key's content as the placeholder"
        );
        assert_eq!(
            rename_ranges(&snapshot, STRING_KEY, "m", occurrence),
            *expected,
            "{why}: the key's caret anchors its own side"
        );
    }
}

/// A class **expression** separates its sides like a class declaration.
#[test]
fn a_class_expression_separates_its_sides() {
    let snapshot = snapshot_for(project(), URI, CLASS_EXPR);
    assert_eq!(
        rename_ranges(&snapshot, CLASS_EXPR, "make", 0),
        edits_of(CLASS_EXPR, "make", &[0, 2]),
        "the static declaration and `Expr.make()`"
    );
    assert_eq!(
        rename_ranges(&snapshot, CLASS_EXPR, "make", 1),
        edits_of(CLASS_EXPR, "make", &[1, 3]),
        "the instance declaration and `new Expr().make()`"
    );
}

/// The separation is the same in TypeScript and JavaScript modes.
#[test]
fn the_same_separation_holds_in_typescript_and_javascript_modes() {
    let static_set = edits_of(PAIR, "m", &[0, 3, 4]);
    let instance_set = edits_of(PAIR, "m", &[1, 2, 5, 6]);
    for uri in [
        "file:///workspace/project/entry/src/main/ets/pages/Index.ts",
        "file:///workspace/project/entry/src/main/ets/pages/Index.js",
    ] {
        let snapshot = snapshot_for_at(uri, PAIR);
        assert_eq!(
            rename_ranges_at(&snapshot, uri, PAIR, position_of(PAIR, "m", 0)),
            static_set,
            "{uri}: the static declaration's set"
        );
        assert_eq!(
            rename_ranges_at(&snapshot, uri, PAIR, position_of(PAIR, "m", 1)),
            instance_set,
            "{uri}: the instance declaration's set"
        );
        assert_eq!(
            rename_ranges_at(&snapshot, uri, PAIR, position_of(PAIR, "m", 3)),
            static_set,
            "{uri}: `this.m()` in the static method"
        );
        assert_eq!(
            rename_ranges_at(&snapshot, uri, PAIR, position_of(PAIR, "m", 2)),
            instance_set,
            "{uri}: `this.m()` in the instance method"
        );
    }
}

/// UTF-16 ranges: the columns after a non-BMP character count it as two units.
#[test]
fn the_columns_are_utf16_after_non_bmp_text() {
    const EMOJI: &str = concat!(
        "class C {\n",
        "  static m() { return 1; }\n",
        "  m() { return 2; }\n",
        "}\n",
        "const e = \"\u{1F600}\";\n",
        "const a = e + C.m();\n",
        "const b = e + new C().m();\n",
    );
    let snapshot = snapshot_for(project(), URI, EMOJI);
    assert_eq!(
        rename_ranges(&snapshot, EMOJI, "m", 0),
        edits_of(EMOJI, "m", &[0, 2]),
        "the static declaration"
    );
    assert_eq!(
        rename_ranges(&snapshot, EMOJI, "m", 1),
        edits_of(EMOJI, "m", &[1, 3]),
        "the instance declaration"
    );
    assert_eq!(
        range_of(EMOJI, "m", 2),
        lsp_types::Range {
            start: lsp_types::Position {
                line: 5,
                character: 16
            },
            end: lsp_types::Position {
                line: 5,
                character: 17
            },
        },
        "the static use's column counts the emoji as two UTF-16 units"
    );
    assert_eq!(
        range_of(EMOJI, "m", 3),
        lsp_types::Range {
            start: lsp_types::Position {
                line: 6,
                character: 22
            },
            end: lsp_types::Position {
                line: 6,
                character: 23
            },
        },
        "the instance use's column counts the emoji as two UTF-16 units"
    );
}

/// The same UTF-16 counting across emoji **and** CJK on a use's own line, and
/// across CRLF line endings; a class body that never closes answers no edit.
#[test]
fn columns_are_utf16_across_wide_text_and_crlf() {
    let snapshot = snapshot_for(project(), URI, WIDE_TEXT);
    assert_eq!(
        rename_ranges(&snapshot, WIDE_TEXT, "run", 0),
        edits_of(WIDE_TEXT, "run", &[0, 2, 3]),
        "the static set"
    );
    assert_eq!(
        rename_ranges(&snapshot, WIDE_TEXT, "run", 1),
        edits_of(WIDE_TEXT, "run", &[1, 4]),
        "the instance set"
    );
    // The protocol column is the UTF-16 count (23), not the code-point count
    // (21) and not the UTF-8 byte count (26).
    for occurrence in [2usize, 3] {
        assert_eq!(
            position_of(WIDE_TEXT, "run", occurrence).character,
            23,
            "occurrence #{occurrence}: the emoji/CJK count as two UTF-16 units each"
        );
    }

    let crlf = snapshot_for(project(), URI, CRLF);
    assert_eq!(
        rename_ranges(&crlf, CRLF, "run", 0),
        edits_of(CRLF, "run", &[0, 2]),
        "CRLF static set"
    );
    assert_eq!(
        rename_ranges(&crlf, CRLF, "run", 1),
        edits_of(CRLF, "run", &[1, 3]),
        "CRLF instance set"
    );

    // The damaged body: no caret answers an edit — the fail-closed answer.
    let damaged = snapshot_for(project(), URI, TRUNCATED_BODY);
    for occurrence in 0..4 {
        assert!(
            rename_answers_no_edit(
                &damaged,
                URI,
                position_of(TRUNCATED_BODY, "run", occurrence)
            ),
            "damaged input caret #{occurrence} answers no edit"
        );
        assert_eq!(
            prepare_rename(
                &damaged,
                URI,
                position_of(TRUNCATED_BODY, "run", occurrence)
            ),
            None,
            "damaged input caret #{occurrence}: prepareRename must not invite a refused rename"
        );
    }
}

/// A class that declares the name on **one** side only: the other side's
/// receiver form is still proved *not* to be a use of it, so it is excluded
/// rather than merged.
#[test]
fn a_wrong_side_receiver_is_excluded_even_when_the_other_side_is_empty() {
    const ONLY_STATIC: &str = concat!(
        "class C {\n",
        "  static run() {}\n",
        "  go() { return this.run(); }\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, ONLY_STATIC);
    assert_eq!(
        rename_ranges(&snapshot, ONLY_STATIC, "run", 0),
        edits_of(ONLY_STATIC, "run", &[0]),
        "the static member's set is its declaration alone"
    );
    assert_eq!(
        rename_ranges(&snapshot, ONLY_STATIC, "run", 1),
        Vec::new(),
        "the instance method's `this.run()` is no rename position"
    );
    assert_eq!(
        prepare_rename(&snapshot, URI, position_of(ONLY_STATIC, "run", 1)),
        None,
        "and prepareRename agrees"
    );

    // The mirror: only an instance member, used from a `static { … }` block.
    const ONLY_INSTANCE: &str = concat!(
        "const run = 1;\n",
        "export class Box {\n",
        "  run() {}\n",
        "  static { this.run(); }\n",
        "}\n",
    );
    let snapshot = preloaded_snapshot_for(ONLY_INSTANCE);
    assert_eq!(
        rename_ranges(&snapshot, ONLY_INSTANCE, "run", 1),
        edits_of(ONLY_INSTANCE, "run", &[1]),
        "the instance member's set is its declaration alone; the block token's caret is refused"
    );
    assert_eq!(
        rename_ranges(&snapshot, ONLY_INSTANCE, "run", 2),
        Vec::new(),
        "the static block's `this.run()` is no rename position"
    );
}

/// The same exclusion on further one-sided shapes — a subclass's `this`, an
/// object literal's method, a constructor access and a bare name in another
/// class's body — where the receiver provably names the other side.
#[test]
fn a_receiver_proved_to_name_the_other_side_is_excluded() {
    for (text, needle, declaration, access, why) in [
        (
            SUBCLASS_STATIC_ONLY,
            "make",
            0usize,
            1usize,
            "`this.make()` in a subclass whose own class declares `make` static only",
        ),
        (
            SUBCLASS_INSTANCE_ONLY,
            "make",
            0,
            1,
            "`this.make()` in a subclass whose own class declares `make` instance only",
        ),
        (
            OBJECT_LITERAL_METHOD_IN_STATIC_INIT,
            "make",
            0,
            2,
            "`this.make()` in an object-literal method of a static initializer",
        ),
        (
            NEW_ON_STATIC_ONLY,
            "make",
            0,
            1,
            "`new As().make()` where `make` is static only",
        ),
        (
            STATIC_ACCESS_ON_INSTANCE_ONLY,
            "make",
            0,
            1,
            "`Bs.make()` where `make` is instance only",
        ),
        (
            BARE_NAME_IN_ANOTHER_CLASS,
            "make",
            0,
            2,
            "a bare `make()` in another class's member body",
        ),
    ] {
        let snapshot = snapshot_for(project(), URI, text);
        assert_eq!(
            rename_ranges(&snapshot, text, needle, declaration),
            edits_of(text, needle, &[declaration]),
            "{why}: the declaration caret answers its own token alone"
        );
        assert!(
            rename_answers_no_edit(&snapshot, URI, position_of(text, needle, access)),
            "{why}: the token names the other side, so it answers no edit"
        );
    }
}

/// A bare `m()` inside a member body follows that body's staticness — a
/// deliberate divergence from the reference, which resolves no bare name to a
/// member at all. The two sets stay disjoint.
#[test]
fn a_bare_name_in_a_member_body_follows_the_bodys_staticness() {
    let snapshot = snapshot_for(project(), URI, BARE);
    assert_eq!(
        rename_ranges(&snapshot, BARE, "m", 0),
        edits_of(BARE, "m", &[0, 3]),
        "the bare `m()` in the static method follows the static side"
    );
    assert_eq!(
        rename_ranges(&snapshot, BARE, "m", 1),
        edits_of(BARE, "m", &[1, 2]),
        "the bare `m()` in the instance method follows the instance side"
    );
    for occurrence in [2, 3] {
        let range = range_of(BARE, "m", occurrence);
        let in_static = rename_ranges(&snapshot, BARE, "m", 0).contains(&range);
        let in_instance = rename_ranges(&snapshot, BARE, "m", 1).contains(&range);
        assert_ne!(
            in_static, in_instance,
            "the bare token #{occurrence} belongs to exactly one side"
        );
    }
}

/// A receiver the layer cannot place beside a name declared on **both** sides:
/// the rename **refuses** rather than answering either member. The `any`
/// receiver's access is the unplaceable one, so the whole member's rename is
/// refused — never a partial edit. The union receiver alone *is* placeable and
/// is covered by [`a_nullish_union_receiver_reads_the_instance_side`].
#[test]
fn an_undecidable_receiver_refuses_rather_than_guessing_a_side() {
    let snapshot = snapshot_for(project(), URI, UNPROVABLE);
    for occurrence in [0, 1] {
        let message = format!(
            "{:?}",
            rename(
                &snapshot,
                URI,
                position_of(UNPROVABLE, "m", occurrence),
                "gone"
            )
            .expect_err("an unplaceable receiver beside both sides refuses")
        );
        assert!(
            message.contains("cannot be resolved to this member"),
            "occurrence #{occurrence}: the refusal names the unplaceable access: {message}"
        );
        assert_eq!(
            prepare_rename(&snapshot, URI, position_of(UNPROVABLE, "m", occurrence)),
            None,
            "occurrence #{occurrence}: prepareRename refuses with it"
        );
    }
    assert_eq!(
        prepare_rename(&snapshot, URI, position_of(UNPROVABLE, "m", 3)),
        None,
        "the `o.m()` caret on `any` is no rename position"
    );
    assert_eq!(
        prepare_rename(&snapshot, URI, position_of(UNPROVABLE, "m", 2)),
        None,
        "and the union receiver refuses with the shape, because its file's `any` access is unplaceable"
    );

    // Control: one side only — with no competing side the access stays in the set.
    const ONE_SIDE: &str = concat!(
        "class C {\n",
        "  m() { return 1; }\n",
        "}\n",
        "export function g(o: any) { return o.m(); }\n",
    );
    let snapshot = snapshot_for(project(), URI, ONE_SIDE);
    assert_eq!(
        rename_ranges(&snapshot, ONE_SIDE, "m", 0),
        edits_of(ONE_SIDE, "m", &[0, 1]),
        "with one side the file itself decides, and the access stays in the set"
    );
}

/// A **nullish union** receiver is a readable type source: `x!.make()` narrows
/// `Un | null` to `Un` and joins the instance member, while the static member's
/// set stays its own declaration.
#[test]
fn a_nullish_union_receiver_reads_the_instance_side() {
    let snapshot = snapshot_for(project(), URI, UNION_NULL);
    assert_eq!(
        rename_ranges(&snapshot, UNION_NULL, "make", 0),
        edits_of(UNION_NULL, "make", &[0]),
        "the static declaration alone"
    );
    assert_eq!(
        rename_ranges(&snapshot, UNION_NULL, "make", 1),
        edits_of(UNION_NULL, "make", &[1, 2]),
        "the instance declaration and `x!.make()`"
    );
    assert_eq!(
        rename_ranges(&snapshot, UNION_NULL, "make", 2),
        edits_of(UNION_NULL, "make", &[1, 2]),
        "and the access caret answers the same instance set"
    );
    assert_eq!(
        applied_rename(&snapshot, UNION_NULL, "make", 1, "renamed"),
        concat!(
            "class Un {\n",
            "  static make() { return 1; }\n",
            "  renamed() { return 2; }\n",
            "}\n",
            "declare const x: Un | null;\n",
            "const u = x!.renamed();\n",
        ),
        "the instance rename rewrites the declaration and `x!.make()`, never the static `make`"
    );
}

/// `x: typeof C` is the class **object**, so `x.m()` is the static member — the
/// one annotation form that flips the side. Reading it as an instance would
/// *prove* the access reads the other side and exclude it, leaving a stale
/// spelling behind: a partial edit instead of a miss.
#[test]
fn a_typeof_annotation_reads_the_static_side() {
    const TYPEOF: &str = concat!(
        "class C {\n",
        "  static m() { return 1; }\n",
        "  m() { return 2; }\n",
        "}\n",
        "const x: typeof C = C;\n",
        "const u = x.m();\n",
    );
    let snapshot = snapshot_for(project(), URI, TYPEOF);
    let static_set = edits_of(TYPEOF, "m", &[0, 2]);
    assert_eq!(
        rename_ranges(&snapshot, TYPEOF, "m", 0),
        static_set,
        "the static declaration"
    );
    assert_eq!(
        rename_ranges(&snapshot, TYPEOF, "m", 1),
        edits_of(TYPEOF, "m", &[1]),
        "the instance declaration"
    );
    assert_eq!(
        rename_ranges(&snapshot, TYPEOF, "m", 2),
        static_set,
        "`x.m()` on a `typeof` value"
    );

    const INSTANCE: &str = concat!(
        "class C {\n",
        "  static m() { return 1; }\n",
        "  m() { return 2; }\n",
        "}\n",
        "declare const x: C;\n",
        "const u = x.m();\n",
    );
    let snapshot = snapshot_for(project(), URI, INSTANCE);
    assert_eq!(
        rename_ranges(&snapshot, INSTANCE, "m", 2),
        edits_of(INSTANCE, "m", &[1, 2]),
        "the control: a plain `C` annotation is the instance side"
    );
    assert_eq!(
        rename_ranges(&snapshot, INSTANCE, "m", 0),
        edits_of(INSTANCE, "m", &[0]),
        "and the static member keeps its declaration alone"
    );
}

/// The receiver shapes this layer cannot place are **refused**, never answered
/// with a partial edit: a `super` access (which needs heritage this layer does
/// not model), a `typeof` alias (not expanded), and `this.constructor` (the
/// class **object** rather than the instance, which no set of a member of the
/// declaring body owns).
#[test]
fn the_unplaceable_receiver_shapes_refuse() {
    // `type Alias = typeof C`: the alias is not expanded, so `x.m()` cannot be
    // placed.
    const ALIAS: &str = concat!(
        "class C {\n",
        "  static m() { return 1; }\n",
        "  m() { return 2; }\n",
        "}\n",
        "type Alias = typeof C;\n",
        "declare const x: Alias;\n",
        "const u = x.m();\n",
    );
    let snapshot = snapshot_for(project(), URI, ALIAS);
    for occurrence in [0, 1] {
        let message = format!(
            "{:?}",
            rename(&snapshot, URI, position_of(ALIAS, "m", occurrence), "gone")
                .expect_err("an unresolvable annotation beside both sides refuses")
        );
        assert!(
            message.contains("cannot be resolved to this member"),
            "occurrence #{occurrence}: the alias indirection refuses: {message}"
        );
        assert_eq!(
            prepare_rename(&snapshot, URI, position_of(ALIAS, "m", occurrence)),
            None,
            "occurrence #{occurrence}: prepareRename must not invite the refused alias receiver"
        );
    }

    // `super.m()` from a static and from an instance method of a subclass.
    const SUPER: &str = concat!(
        "class Base {\n",
        "  static m() { return 1; }\n",
        "  m() { return 2; }\n",
        "}\n",
        "class Sub extends Base {\n",
        "  static go() { return super.m(); }\n",
        "  run() { return super.m(); }\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, SUPER);
    for occurrence in [0, 1] {
        let message = format!(
            "{:?}",
            rename(&snapshot, URI, position_of(SUPER, "m", occurrence), "gone")
                .expect_err("`super` needs heritage this layer does not model")
        );
        assert!(
            message.contains("cannot be resolved to this member"),
            "occurrence #{occurrence}: `super` refuses rather than merge: {message}"
        );
        assert_eq!(
            prepare_rename(&snapshot, URI, position_of(SUPER, "m", occurrence)),
            None,
            "occurrence #{occurrence}: prepareRename must not invite the refused `super` receiver"
        );
    }

    // `this.constructor.m()`: the constructor property is the class **object**
    // (`typeof C`), so the access is no member of the declaring body on either
    // side — the reference refuses the token outright (`canRename: false`), and
    // the token therefore belongs to no set *and* to no refusal.
    const CONSTRUCTOR: &str = concat!(
        "class C {\n",
        "  static m() { return 1; }\n",
        "  m() { return 2; }\n",
        "  go() { return this.constructor.m(); }\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, CONSTRUCTOR);
    assert_eq!(
        rename_ranges(&snapshot, CONSTRUCTOR, "m", 0),
        edits_of(CONSTRUCTOR, "m", &[0]),
        "the static member is its declaration alone"
    );
    assert_eq!(
        rename_ranges(&snapshot, CONSTRUCTOR, "m", 1),
        edits_of(CONSTRUCTOR, "m", &[1]),
        "the instance member keeps its declaration: the class-object access is nobody's"
    );
    assert!(
        rename_answers_no_edit(&snapshot, URI, position_of(CONSTRUCTOR, "m", 2)),
        "and the access itself answers no edit"
    );
    assert_eq!(
        applied_rename(&snapshot, CONSTRUCTOR, "m", 1, "gone"),
        CONSTRUCTOR.replace("  m() { return 2; }", "  gone() { return 2; }"),
        "so the applied text keeps `this.constructor.m()` stale-free of the rename"
    );
    assert_eq!(
        prepare_rename(&snapshot, URI, position_of(CONSTRUCTOR, "m", 0)),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: range_of(CONSTRUCTOR, "m", 0),
            placeholder: "m".to_string(),
        }),
        "the static caret still prepares, with its own token"
    );
}

/// The remaining unplaceable receiver shapes answer no edit at all, and
/// `prepareRename` does not invite them.
#[test]
fn the_unplaceable_receiver_shapes_answer_no_edit() {
    for (text, needle, carets, why) in [
        (
            SHADOWED_CLASS_NAME,
            "make",
            &[0usize, 1, 2][..],
            "a parameter of type `any` shadowing the class name",
        ),
        (
            PARENTHESIZED_NEW,
            "make",
            &[0, 1, 2, 3][..],
            "parenthesized `new`",
        ),
        (
            INSTANCE_TYPE,
            "make",
            &[0, 1, 2][..],
            "`InstanceType<typeof It>`",
        ),
        (
            COMPUTED_KEY,
            "make",
            &[0, 1, 2, 3][..],
            "computed-key declarations",
        ),
    ] {
        let snapshot = snapshot_for(project(), URI, text);
        for occurrence in carets {
            let position = position_of(text, needle, *occurrence);
            assert!(
                rename_answers_no_edit(&snapshot, URI, position),
                "{why}: caret #{occurrence} answers no edit — the layer cannot place the receiver"
            );
            assert_eq!(
                prepare_rename(&snapshot, URI, position),
                None,
                "{why}: caret #{occurrence} — prepareRename must not invite a refused rename"
            );
        }
    }
}

/// A receiver that provably names **another** type body is excluded, not
/// refused: neither class's rename may swallow the other's access.
#[test]
fn an_unrelated_classs_access_is_excluded_not_refused() {
    let snapshot = snapshot_for(project(), URI, UNRELATED_CLASSES);
    assert_eq!(
        rename_ranges(&snapshot, UNRELATED_CLASSES, "make", 0),
        edits_of(UNRELATED_CLASSES, "make", &[0, 2]),
        "`Left`'s static declaration and `Left.make()`"
    );
    assert_eq!(
        rename_ranges(&snapshot, UNRELATED_CLASSES, "make", 1),
        edits_of(UNRELATED_CLASSES, "make", &[1, 3]),
        "`Right`'s instance declaration and `new Right().make()`"
    );
}

/// A heritage clause is **side-aware**: the inherited pair stays apart while
/// each `this` joins its own side with the proof.
#[test]
fn a_heritage_this_reads_the_inherited_side() {
    let snapshot = snapshot_for(project(), URI, HERITAGE_SUB);
    assert_eq!(
        rename_ranges(&snapshot, HERITAGE_SUB, "make", 0),
        edits_of(HERITAGE_SUB, "make", &[0, 3]),
        "the static declaration and the subclass's static `this.make()`"
    );
    assert_eq!(
        rename_ranges(&snapshot, HERITAGE_SUB, "make", 1),
        edits_of(HERITAGE_SUB, "make", &[1, 2]),
        "the instance declaration and the subclass's instance `this.make()`"
    );
    assert_eq!(
        rename_ranges(&snapshot, HERITAGE_SUB, "make", 2),
        edits_of(HERITAGE_SUB, "make", &[1, 2]),
        "the instance `this.make()` caret answers the instance set"
    );
    assert_eq!(
        rename_ranges(&snapshot, HERITAGE_SUB, "make", 3),
        edits_of(HERITAGE_SUB, "make", &[0, 3]),
        "the static `this.make()` caret answers the static set"
    );
    assert_eq!(
        applied_rename(&snapshot, HERITAGE_SUB, "make", 0, "renamed"),
        concat!(
            "class BaseH {\n",
            "  static renamed() { return 1; }\n",
            "  make() { return 2; }\n",
            "}\n",
            "class SubH extends BaseH {\n",
            "  go() { return this.make(); }\n",
            "  static build() { return this.renamed(); }\n",
            "}\n",
        ),
        "the static rename rewrites the static declaration and the subclass's static `this`"
    );
    assert_eq!(
        applied_rename(&snapshot, HERITAGE_SUB, "make", 1, "renamed"),
        concat!(
            "class BaseH {\n",
            "  static make() { return 1; }\n",
            "  renamed() { return 2; }\n",
            "}\n",
            "class SubH extends BaseH {\n",
            "  go() { return this.renamed(); }\n",
            "  static build() { return this.make(); }\n",
            "}\n",
        ),
        "the instance rename rewrites the instance declaration and the subclass's instance `this`, never the inherited static member"
    );
}

/// A heritage clause that declares the name on one side only still carries that
/// side: the subclass's matching `this` joins it and the other side's is
/// refused.
#[test]
fn a_heritage_this_reads_the_only_inherited_side() {
    let snapshot = snapshot_for(project(), URI, HERITAGE_STATIC_ONLY);
    assert_eq!(
        rename_ranges(&snapshot, HERITAGE_STATIC_ONLY, "make", 0),
        edits_of(HERITAGE_STATIC_ONLY, "make", &[0, 2]),
        "the inherited static member and the subclass's static `this.make()`"
    );
    assert!(
        rename_answers_no_edit(&snapshot, URI, position_of(HERITAGE_STATIC_ONLY, "make", 1)),
        "the subclass's instance `this.make()` names no instance member"
    );
    assert_eq!(
        applied_rename(&snapshot, HERITAGE_STATIC_ONLY, "make", 0, "renamed"),
        concat!(
            "class Base5 { static renamed() { return 1; } }\n",
            "class Sub5 extends Base5 {\n",
            "  run() { return this.make(); }\n",
            "  static build() { return this.renamed(); }\n",
            "}\n",
        ),
        "the static rename rewrites the inherited static member and the subclass's static `this` alone"
    );

    let snapshot = snapshot_for(project(), URI, HERITAGE_INSTANCE_ONLY);
    assert_eq!(
        rename_ranges(&snapshot, HERITAGE_INSTANCE_ONLY, "make", 0),
        edits_of(HERITAGE_INSTANCE_ONLY, "make", &[0, 2]),
        "the inherited instance member and the subclass's instance `this.make()`"
    );
    assert!(
        rename_answers_no_edit(
            &snapshot,
            URI,
            position_of(HERITAGE_INSTANCE_ONLY, "make", 1)
        ),
        "the subclass's static `this.make()` names no static member"
    );
    assert_eq!(
        applied_rename(&snapshot, HERITAGE_INSTANCE_ONLY, "make", 0, "renamed"),
        concat!(
            "class Base6 { renamed() { return 1; } }\n",
            "class Sub6 extends Base6 {\n",
            "  static build() { return this.make(); }\n",
            "  run() { return this.renamed(); }\n",
            "}\n",
        ),
        "the instance rename rewrites the inherited instance member and the subclass's instance `this` alone"
    );
}

/// A member value read into an object literal (`const o = { m: C.m }`) is the
/// class's static member; the literal's own key and its `o.m()` use are the
/// **literal's** property — a third symbol the reference renames on its own.
#[test]
fn an_object_literal_member_value_is_not_the_members_use() {
    const LITERAL: &str = concat!(
        "class C {\n",
        "  static m() { return 1; }\n",
        "  m() { return 2; }\n",
        "}\n",
        "const o = { m: C.m };\n",
        "const u = o.m();\n",
    );
    let snapshot = snapshot_for(project(), URI, LITERAL);
    assert_eq!(
        rename_ranges(&snapshot, LITERAL, "m", 0),
        edits_of(LITERAL, "m", &[0, 3]),
        "the static member is its declaration and the `C.m` value"
    );
    assert_eq!(
        rename_ranges(&snapshot, LITERAL, "m", 1),
        edits_of(LITERAL, "m", &[1]),
        "the instance member is its declaration alone"
    );
    // The literal's key is a property symbol of its own
    // (`R0-OBJECT-PROPERTY-SYMBOL`): its pair is the key and the `o.m()` access,
    // while `C.m` stays the static member's value read, and the class member's
    // carets never reach either.
    for caret in [2, 4] {
        assert_eq!(
            rename_ranges(&snapshot, LITERAL, "m", caret),
            edits_of(LITERAL, "m", &[2, 4]),
            "the literal's property caret #{caret} answers the key and its access"
        );
    }
    assert!(
        prepare_rename(&snapshot, URI, position_of(LITERAL, "m", 2)).is_some(),
        "the literal's key is a renamable property of its own"
    );
}

// ------------------------------------------------------- cross-file and table

const LIB: &str = "entry/src/main/ets/lib.ets";
const PAGE: &str = "entry/src/main/ets/pages/page.ets";

/// The declaring module: a class with both sides and one use of each.
const CROSS_LIB: &str = concat!(
    "export class C {\n",
    "  static m() { return 1; }\n",
    "  m() { return 2; }\n",
    "  static go() { return this.m(); }\n",
    "  run() { return this.m(); }\n",
    "}\n",
);

/// The importer: every receiver form, each on its own side.
const CROSS_PAGE: &str = concat!(
    "import { C } from '../lib';\n",
    "export const a = C.m();\n",
    "export const b = new C().m();\n",
    "export const c = new C();\n",
    "export const d = c.m();\n",
);

/// The cross-file sets, with the importer **open** and with it **closed on
/// disk** (preloaded): the same content answers the same `(uri, range)` pairs,
/// each side keeps its own page tokens, and the static apply rewrites only the
/// static spellings.
#[test]
fn an_open_and_a_closed_importer_answer_the_same_cross_file_sets() {
    let mut open_project = Project::new();
    let lib_uri = open_project.open(LIB, CROSS_LIB);
    let page_uri = open_project.open(PAGE, CROSS_PAGE);
    assert!(open_project.snapshot().is_open(&page_uri));
    open_project.host.preload_project();
    let open_snapshot = open_project.snapshot();

    let mut closed_project = Project::new();
    let closed_lib_uri = closed_project.open(LIB, CROSS_LIB);
    closed_project.write(PAGE, CROSS_PAGE);
    closed_project.host.preload_project();
    let closed_snapshot = closed_project.snapshot();

    // The two hosts live in two tempdirs, so the pairs are compared by the
    // document's **project-relative** path and its exact range.
    let static_set = vec![
        ("lib.ets".to_string(), range_of(CROSS_LIB, "m", 0)),
        ("lib.ets".to_string(), range_of(CROSS_LIB, "m", 2)),
        ("page.ets".to_string(), range_of(CROSS_PAGE, "m", 0)),
    ];
    let instance_set = vec![
        ("lib.ets".to_string(), range_of(CROSS_LIB, "m", 1)),
        ("lib.ets".to_string(), range_of(CROSS_LIB, "m", 3)),
        ("page.ets".to_string(), range_of(CROSS_PAGE, "m", 1)),
        ("page.ets".to_string(), range_of(CROSS_PAGE, "m", 2)),
    ];
    assert_eq!(
        relative_cross_file_ranges(&open_snapshot, &lib_uri, CROSS_LIB, "m", 0),
        static_set,
        "open importer: the static declaration's set"
    );
    assert_eq!(
        relative_cross_file_ranges(&open_snapshot, &lib_uri, CROSS_LIB, "m", 1),
        instance_set,
        "open importer: the instance declaration's set"
    );
    assert_eq!(
        relative_cross_file_ranges(&closed_snapshot, &closed_lib_uri, CROSS_LIB, "m", 0),
        static_set,
        "closed, preloaded importer: the same static set"
    );
    assert_eq!(
        relative_cross_file_ranges(&closed_snapshot, &closed_lib_uri, CROSS_LIB, "m", 1),
        instance_set,
        "closed, preloaded importer: the same instance set"
    );
    assert!(
        rename_requires_complete_project(
            &closed_snapshot,
            &closed_lib_uri,
            position_of(CROSS_LIB, "m", 0)
        ),
        "an exported body's member is a table-dependent shape, and the preloaded table answers it"
    );

    // The static rename's applied text, file by file: only the static
    // spellings change.
    let edit = rename(
        &open_snapshot,
        &lib_uri,
        position_of(CROSS_LIB, "m", 0),
        "srun",
    )
    .expect("valid new name")
    .expect("the cross-file rename answers");
    let mut by_file: BTreeMap<String, Vec<(lsp_types::Range, String)>> = BTreeMap::new();
    for (uri, file_edits) in edit.changes.expect("changes are keyed per document") {
        by_file.insert(
            uri.as_str().to_string(),
            file_edits
                .into_iter()
                .map(|edit| (edit.range, edit.new_text))
                .collect(),
        );
    }
    assert_eq!(
        apply_edits(CROSS_LIB, &by_file[&lib_uri]),
        concat!(
            "export class C {\n",
            "  static srun() { return 1; }\n",
            "  m() { return 2; }\n",
            "  static go() { return this.srun(); }\n",
            "  run() { return this.m(); }\n",
            "}\n",
        ),
        "the declaring module: only its static declaration and static `this.m()`"
    );
    assert_eq!(
        apply_edits(CROSS_PAGE, &by_file[&page_uri]),
        concat!(
            "import { C } from '../lib';\n",
            "export const a = C.srun();\n",
            "export const b = new C().m();\n",
            "export const c = new C();\n",
            "export const d = c.m();\n",
        ),
        "the importer: only `C.m`, never `new C().m` nor `c.m`"
    );
}

/// The same set with each document named by its project-relative path, so two
/// hosts in two tempdirs compare equal.
fn relative_cross_file_ranges(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<(String, lsp_types::Range)> {
    cross_file_ranges(snapshot, uri, source, needle, occurrence)
        .into_iter()
        .map(|(uri, range)| {
            let path = uri.path().as_str().to_string();
            let name = ["lib.ets", "page.ets"]
                .into_iter()
                .find(|name| path.ends_with(name))
                .unwrap_or("?")
                .to_string();
            (name, range)
        })
        .collect()
}

/// The `(uri, range)` set a rename answers across documents.
fn cross_file_ranges(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<(lsp_types::Uri, lsp_types::Range)> {
    let Some(edit) = rename(
        snapshot,
        uri,
        position_of(source, needle, occurrence),
        "renamed",
    )
    .expect("valid new name") else {
        return Vec::new();
    };
    let mut ranges: Vec<(lsp_types::Uri, lsp_types::Range)> = edit
        .changes
        .expect("changes are keyed per document")
        .into_iter()
        .flat_map(|(uri, edits)| edits.into_iter().map(move |edit| (uri.clone(), edit.range)))
        .collect();
    ranges.sort_by_key(|(uri, range)| (uri.as_str().to_string(), range.start.line));
    ranges
}

/// A cross-file use whose receiver the layer cannot resolve must **refuse** the
/// rename rather than answer a partial edit: the page's `o.m()` may be the
/// member, and no edit set this layer can prove would include it.
#[test]
fn a_cross_file_undecidable_receiver_refuses_the_rename() {
    const PAGE_ANY: &str = concat!(
        "import { C } from '../lib';\n",
        "export function f(o: any) { return o.m(); }\n",
    );
    let mut project = Project::new();
    let lib_uri = project.open(LIB, CROSS_LIB);
    project.open(PAGE, PAGE_ANY);
    project.host.preload_project();
    let snapshot = project.snapshot();
    let message = format!(
        "{:?}",
        rename(&snapshot, &lib_uri, position_of(CROSS_LIB, "m", 0), "gone")
            .expect_err("an unprovable cross-file receiver refuses")
    );
    assert!(
        message.contains("cannot be resolved to this member"),
        "the refusal names the undecidable access: {message}"
    );
    assert_eq!(
        prepare_rename(&snapshot, &lib_uri, position_of(CROSS_LIB, "m", 0)),
        None,
        "and prepareRename refuses with it"
    );
}

/// A malformed declaring file: the recovery path must not answer the other
/// side's token. The class body never closes, so the static member's own body
/// is unreadable — the rename either refuses or answers only tokens it can
/// still prove.
#[test]
fn a_truncated_class_never_answers_the_other_side() {
    const TRUNCATED: &str = concat!(
        "class C {\n",
        "  static m() { return 1; }\n",
        "  m() { return 2;\n",
    );
    let snapshot = snapshot_for(project(), URI, TRUNCATED);
    for occurrence in [0, 1] {
        let ranges = rename_ranges(&snapshot, TRUNCATED, "m", occurrence);
        let other = range_of(TRUNCATED, "m", 1 - occurrence);
        assert!(
            !ranges.contains(&other),
            "occurrence #{occurrence} never rewrites the other side's token: {ranges:?}"
        );
    }
    assert_eq!(
        rename_ranges(&snapshot, TRUNCATED, "m", 0),
        edits_of(TRUNCATED, "m", &[0]),
        "the static declaration's set stays its own token"
    );
    assert_eq!(
        rename_ranges(&snapshot, TRUNCATED, "m", 1),
        edits_of(TRUNCATED, "m", &[1]),
        "the instance declaration's set stays its own token"
    );
}

// ------------------------------------------------------------------- harness

struct Project {
    temp: tempfile::TempDir,
    host: AnalysisHost,
}

impl Project {
    fn new() -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let model = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: root.join("entry"),
                source_root: root.join("entry/src/main/ets"),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "member-static-scope".to_string(),
        });
        Project {
            temp,
            host: AnalysisHost::new(model, Arc::new(SdkModel::empty())),
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.temp.path().join(rel)
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
        path
    }

    fn open(&mut self, rel: &str, text: &str) -> String {
        let path = self.write(rel, text);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

/// The boundary the binder's member merge hides best: a **bodyless signature**
/// on each side (`static m(): void;` beside `m(): void;`). The reference reads
/// them as two symbols and reports `2387 Function overload must be static` on
/// the shape while still separating the sets, so the group split cannot lean on
/// a body being present.
#[test]
fn bodyless_signatures_on_two_sides_are_two_symbols() {
    const BODYLESS: &str = concat!(
        "class C {\n",
        "  static m(): void;\n",
        "  m(): void;\n",
        "  static go() { this.m(); }\n",
        "  run() { this.m(); }\n",
        "}\n",
    );
    let snapshot = snapshot_for(project(), URI, BODYLESS);
    let static_set = edits_of(BODYLESS, "m", &[0, 2]);
    assert_eq!(
        rename_ranges(&snapshot, BODYLESS, "m", 0),
        static_set,
        "the static signature and its own use"
    );
    assert_eq!(
        rename_ranges(&snapshot, BODYLESS, "m", 2),
        static_set,
        "`this.m()` in the static method"
    );
    let instance_set = edits_of(BODYLESS, "m", &[1, 3]);
    assert_eq!(
        rename_ranges(&snapshot, BODYLESS, "m", 1),
        instance_set,
        "the instance signature and its own use"
    );
    assert_eq!(
        rename_ranges(&snapshot, BODYLESS, "m", 3),
        instance_set,
        "`this.m()` in the instance method"
    );

    // The same boundary on an **ambient** class, whose members are read through
    // a class-object receiver and an annotated instance: the two `sig`
    // signatures are still two symbols.
    const AMBIENT: &str = concat!(
        "declare class Sig {\n",
        "  static sig(): void;\n",
        "  sig(): void;\n",
        "}\n",
        "declare const s: Sig;\n",
        "const a = Sig.sig();\n",
        "const b = s.sig();\n",
    );
    let snapshot = snapshot_for(project(), URI, AMBIENT);
    assert_eq!(
        rename_ranges(&snapshot, AMBIENT, "sig", 0),
        edits_of(AMBIENT, "sig", &[0, 2]),
        "the ambient static signature and `Sig.sig()`"
    );
    assert_eq!(
        rename_ranges(&snapshot, AMBIENT, "sig", 1),
        edits_of(AMBIENT, "sig", &[1, 3]),
        "the ambient instance signature and `s.sig()`"
    );
}

// ------------------------------------------------------- closed residual pins

/// `this.constructor.make()` is the class **object** (`typeof Ctor`), not the
/// instance: no member set of the declaring body owns it, and the reference
/// refuses the token outright (`canRename: false`). This pin asserts the token
/// leaves the instance set and is renameable by nobody.
#[test]
fn this_constructor_is_not_an_instance_receiver() {
    let snapshot = snapshot_for(project(), URI, THIS_CONSTRUCTOR_RECEIVER);
    assert_eq!(
        rename_ranges(&snapshot, THIS_CONSTRUCTOR_RECEIVER, "make", 1),
        edits_of(THIS_CONSTRUCTOR_RECEIVER, "make", &[1]),
        "the instance declaration's set is its own token"
    );
    assert!(
        rename_answers_no_edit(
            &snapshot,
            URI,
            position_of(THIS_CONSTRUCTOR_RECEIVER, "make", 2)
        ),
        "`this.constructor.make()` is renameable by nobody"
    );
}

/// `this.make()` inside a plain `function` nested in a member body is a
/// spelling no rename owns — a plain function's `this` is dynamic, not the
/// class. The reference refuses both tokens (`canRename: false`, empty sets),
/// and this pin asserts the caret answers no edit.
#[test]
fn a_plain_functions_this_is_not_the_members_receiver() {
    let snapshot = snapshot_for(project(), URI, PLAIN_FUNCTION_THIS);
    for (occurrence, label) in [
        (2usize, "the static method's nested function"),
        (3, "the instance method's nested function"),
    ] {
        assert!(
            rename_answers_no_edit(
                &snapshot,
                URI,
                position_of(PLAIN_FUNCTION_THIS, "make", occurrence)
            ),
            "{label}: a plain function's `this` is not the member's receiver, so the caret \
             must answer no edit"
        );
    }
}

///  three `static` shapes through the public features, with the
/// reference evidence behind each answer.
///
/// The reference (vanilla TS 4.9.5 and DevEco 26.0.0.851's ETS build,
/// `compilerSha256` a5edb97f…) parses `static #s = 1` as a **static private**
/// member with zero diagnostics; the parser's CST agrees (`tests/syntax/parser.rs`
/// pins `static #secret = 6;` as a field named `#secret`). `static 1n = 1` and
/// `static @dec x = 1` are **rejected** — TS 1068/1128/1434 and TS 1436 in
/// vanilla, TS 1005/1128 and `';' expected.` in ETS — and the reference reads
/// `static` as the member's own name, while the parser models an unnamed
/// `Statement`.
///
/// All three answer **no navigation** here: a private name is not a bound symbol
/// on either side of this layer, and the two rejected shapes have no member to
/// name. The public `m()` of the same private fixture is navigable below, so the
/// empty answers are these shapes' own limit rather than a dead feature. What
///  changes is the **side** the `static` walk reads for the first shape
/// (`Side::Static`, matching the parser and the reference); that is pinned where
/// the walk lives, by
/// `features::navigation::tokens::tests::the_static_modifier_walk_reads_the_shared_table_at_the_references_width`.
#[test]
fn the_static_private_and_the_rejected_shapes_answer_no_navigation() {
    // A static private field and a static method that reads it, beside a public
    // static method that **is** navigable.
    const PRIVATE: &str = "class A {\n  static #s = 1;\n  static hide(): number { return this.#s; }\n  static show(): number { return 1; }\n}\n";
    let snapshot = preloaded_snapshot_for(PRIVATE);
    let private_at = position_of(PRIVATE, "#s", 0);
    assert!(
        rename_answers_no_edit(&snapshot, URI, private_at),
        "a static private member is not renamed"
    );
    assert_eq!(definition_at(&snapshot, PRIVATE, "#s", 0), None);
    assert!(reference_ranges(&snapshot, PRIVATE, "#s", 0).is_empty());
    // The control: the fixture's own public static member answers every feature,
    // so the private answers above are the private shape's limit.
    assert_eq!(
        rename_ranges(&snapshot, PRIVATE, "show", 0).len(),
        1,
        "the public static member's declaration is renamed"
    );
    assert!(definition_at(&snapshot, PRIVATE, "show", 0).is_some());

    // The two shapes the reference rejects: no member, no navigation, whichever
    // token the caret sits on.
    for (source, needles) in [
        ("class A {\n  static 1n = 1;\n}\n", &["1n", "static"][..]),
        (
            "class A {\n  static @dec x = 1;\n}\n",
            &["x", "static", "@dec"][..],
        ),
    ] {
        let snapshot = preloaded_snapshot_for(source);
        for needle in needles {
            let position = position_of(source, needle, 0);
            assert!(
                rename_answers_no_edit(&snapshot, URI, position),
                "{source}: renaming `{needle}` answers no edit"
            );
            assert_eq!(
                definition_at(&snapshot, source, needle, 0),
                None,
                "{source}: `{needle}` defines nothing"
            );
            assert!(
                reference_ranges(&snapshot, source, needle, 0).is_empty(),
                "{source}: `{needle}` has no references"
            );
        }
    }
}
