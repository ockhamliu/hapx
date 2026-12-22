//! **TS 6133 — an unused import binding is a warning**, published
//! by both LSP document diagnostics and `hapx check --profile semantic/full`.
//!
//! # The defect
//!
//! A real `hapx new` project reads:
//!
//! ```ts
//! import { Want, UIAbility } from "@kit.AbilityKit";
//!
//! export function existingImportProbe(want: Want): Want {
//!     return want
//! }
//! ```
//!
//! `UIAbility` is never read. Neither the LSP pull diagnostics nor
//! `hapx check --profile semantic/full` said anything about it, so the editor
//! could not flag or dim the dead binding. The rule is the TypeScript
//! checker's `noUnusedLocals` family, carried by the same customized
//! TypeScript 4.9.5 the rest of the reference surface comes from, and it
//! anchors on the **local binding token** — not on the whole import statement,
//! and not on the sibling specifier that *is* used.
//!
//! # What this file pins
//!
//! * **The repro itself** — one warning, on `UIAbility`'s token and nowhere
//!   else, with `Want` silent.
//! * **Clause shapes** — default, named, aliased-named, namespace and
//!   `type`-modified, each with a used and an unused case.
//! * **What counts as a use** — a value read, a type-annotation read, a
//!   qualified namespace read, a local `export { Foo }`, a decorator, a
//!   heritage callee, a shorthand object property.
//! * **What does not** — a member position (`config.UIAbility`), an
//!   object-literal key, a class field, an interface member, a class method,
//!   a destructured key, the import clause's own tokens, the alias side of
//!   `import { A as B }`, and a side-effect import (which binds nothing).
//! * **Shadowing is by identity** — a same-named parameter, local, nested
//!   block, type parameter or catch binding must not clear the warning, and
//!   neither does a **module-level redeclaration**: the import loses the name
//!   in whatever namespace the redeclaration occupies, so the verdict does not
//!   depend on whether the redeclaring binding is itself read.
//! * **The remaining flat-run shapes** — a member name in type space
//!   (`other.T`), a mapped type's parameter and an `infer` clause's name (both
//!   declare), the ArkUI leading-dot tolerance element (`{ .width(T) }`, the
//!   one object-literal shape still on the token path), and the `for`-header
//!   shapes that are **code** rather than a member list: a real read inside
//!   them must clear, a key, a member name or a label must not. An object
//!   literal's ordinary member roles are read from the structured member nodes
//!   added — `PropertyAssignment`,
//!   `ShorthandPropertyAssignment`, a method `FunctionDeclaration`,
//!   `SpreadElement`, or an ordinary expression node.
//! * **The clause reader's edges** — `import { from }` binds nothing,
//!   `import { T as }` still reports, and a destructuring **assignment**
//!   target is a reference rather than a write.
//! * **The pipeline** — the warning is a declaration-stage diagnostic, so
//!   `--profile syntax` never runs it while `semantic` and `full` do, and the
//!   LSP projection carries the same code, severity and range.
//! * **The object-literal method body** —: an import shadowed by a
//!   same-named local or parameter inside `{ m() { … } }` is still reported,
//!   a genuine read clears it, and both verdicts are the class method body's,
//!   through the LSP projection and both check profiles.
//! * **Failure and cleanup** — an unresolved module, a malformed clause and a
//!   truncated import answer without a panic and without disturbing the parse
//!   and resolution diagnostics; two queries on one snapshot are identical and
//!   cost no provider read; nothing survives a close or a rebuild.
//!
//! # Layering
//!
//! The rule lives in [`arkts_lsp::analysis::unused_imports`], the module that
//! owns the declaration/binder semantics, and reaches nothing outside `src/`
//! lower layers: no `lsp_types` (the protocol projection stays in
//! `features::diagnostics`), no `features::navigation`, no snapshot, no
//! provider, no cache. The tests below drive it two ways — directly, over a
//! `bind_parsed` scope, for the rule's own shapes, and through the check
//! pipeline plus the LSP adapter, for the integration contracts.

use std::path::Path;
use std::sync::Arc;

use arkts_lsp::analysis::bind_parsed;
use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::analysis::unused_imports::unused_import_diagnostics;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::diagnostics::{internal_diagnostics, to_lsp_diagnostic};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::syntax::config::ParseConfig;
use arkts_lsp::syntax::parse_with_config;
use arkts_lsp::text::{LanguageKind, TextRange, path_to_uri};

use arkts_lsp_test_support::answers::codes;
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::snapshot::{document_for, host_with};

// ---------------------------------------------------------------- fixture

const ROOT: &str = "/unused-import/project";
const ETS_ROOT: &str = "/unused-import/project/entry/src/main/ets";
const OH_MODULES: &str = "/unused-import/project/entry/oh_modules";
const PAGE: &str = "/unused-import/project/entry/src/main/ets/pages/Index.ets";
/// The `@kit.AbilityKit` package the repro imports: published as a real
/// `oh_modules` entry so the resolution stage has nothing to report and the
/// pipeline assertions stay about the declaration stage.
const KIT: &str = "/unused-import/project/entry/oh_modules/@kit/AbilityKit/index.ets";
const KIT_TEXT: &str = "export interface Want {\n}\nexport class UIAbility {\n}\n";

/// The issue's verbatim repro, indentation included: `UIAbility` is imported
/// and never read; `Want` is imported and read twice (a parameter annotation
/// and the return type).
const REPRO: &str = concat!(
    "import { Want, UIAbility } from \"@kit.AbilityKit\";\n",
    "\n",
    "export function existingImportProbe(want: Want): Want {\n",
    "    return want\n",
    "}\n",
);

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: ROOT.into(),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: ROOT.into(),
            source_root: ETS_ROOT.into(),
            language: LanguageKind::ArkTs,
            dependencies: Default::default(),
            oh_modules_roots: vec![OH_MODULES.into()],
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "unused-import-diagnostic".to_string(),
    })
}

/// The rule's own answer for `source`: bind the file, then run the rule over
/// the same CST and the same scope the declaration stage binds.
///
/// `ParseConfig::default()` *is* [`ParseConfig::arkts`] today; the ArkUI cases
/// below still name it, because they are about the real DSL parse and a test
/// that depends on the alias is testing the wrong thing.
fn rule(source: &str) -> Vec<Diagnostic> {
    rule_with(source, ParseConfig::arkts())
}

/// [`rule`] under an explicit configuration.
fn rule_with(source: &str, config: ParseConfig) -> Vec<Diagnostic> {
    let parsed = parse_with_config(source, config);
    unused_import_diagnostics(&parsed.green, &bind_parsed(&parsed))
}

/// The names `rule` reports, in its own order — the shape every
/// must-clear / must-report assertion below compares.
fn rule_names(source: &str) -> Vec<String> {
    rule(source)
        .iter()
        .map(|diagnostic| {
            diagnostic
                .message
                .strip_prefix('\'')
                .and_then(|message| {
                    message.strip_suffix("' is declared but its value is never read.")
                })
                .expect("the reference message shape")
                .to_string()
        })
        .collect()
}

/// Assert that `source` leaves `T` — the only imported binding every case here
/// binds — unreported, with the case's own name in the failure message.
fn assert_clears(label: &str, source: &str) {
    assert_eq!(
        rule_names(source),
        Vec::<String>::new(),
        "{label}: a real read must clear the binding: {:?}",
        show(source)
    );
}

/// Assert that `source` still reports `T` as unused.
fn assert_reports(label: &str, source: &str) {
    assert_reports_binding("T", label, source);
}

/// [`assert_reports`] for a case whose only imported binding is named
/// something other than `T` — a mapped type's `K`, an `infer`'d `U`, a
/// namespace `ns`. The shape of the assertion is the same; only the name the
/// rule must name in its message changes.
fn assert_reports_binding(binding: &str, label: &str, source: &str) {
    assert_eq!(
        rule_names(source),
        vec![binding.to_string()],
        "{label}: this is not a read, so the warning stands: {:?}",
        show(source)
    );
}

/// The rule's answer as `(range, name)` pairs, in the order the rule emits.
fn reported(source: &str) -> Vec<(TextRange, String)> {
    rule(source)
        .into_iter()
        .map(|diagnostic| {
            (
                diagnostic.range,
                source[usize::from(diagnostic.range.start())..usize::from(diagnostic.range.end())]
                    .to_string(),
            )
        })
        .collect()
}

/// The byte span of the `nth` (0-based) whole-word `needle` in `text`.
fn span_of(text: &str, needle: &str, nth: usize) -> TextRange {
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$';
    let bytes = text.as_bytes();
    let mut search = 0usize;
    let mut found = None;
    for _ in 0..=nth {
        let at = loop {
            let at = text[search..].find(needle).expect("needle present") + search;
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
    TextRange::new(
        (found.expect("tracked") as u32).into(),
        ((found.expect("tracked") + needle.len()) as u32).into(),
    )
}

/// `rule`'s answer with each range spelled out, for a failure message.
fn show(source: &str) -> Vec<String> {
    rule(source)
        .into_iter()
        .map(|diagnostic| {
            format!(
                "{} {:?} {}..{} {}",
                diagnostic.code.number(),
                diagnostic.severity,
                u32::from(diagnostic.range.start()),
                u32::from(diagnostic.range.end()),
                diagnostic.message
            )
        })
        .collect()
}

/// The pipeline's unused-import warnings and nothing else.
///
/// The repro's `@kit.AbilityKit` is a **scoped** package, and the in-memory
/// loader publishes no listing for its `@scope/` container, so the resolution
/// stage reports that import as `4001` alongside. That is a separate rule with
/// a separate owner (and its own tests in `r1_input_policy.rs`); the claims
/// below are about what the declaration stage contributes, so they read the
/// declaration stage's codes out of the full pipeline answer.
fn unused_warnings(diagnostics: &[Diagnostic]) -> Vec<&Diagnostic> {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::DeclarationUnusedImport)
        .collect()
}

/// The same subset as `(code, severity, range)` triples, for a cross-entry
/// comparison between the pipeline and the LSP projection.
fn warning_shapes(diagnostics: &[Diagnostic]) -> Vec<(u32, Severity, TextRange)> {
    unused_warnings(diagnostics)
        .into_iter()
        .map(|diagnostic| {
            (
                diagnostic.code.number(),
                diagnostic.severity,
                diagnostic.range,
            )
        })
        .collect()
}

/// One hermetic host: a memory loader holding the "disk", and a snapshot with
/// `PAGE` open. Nothing reaches a real filesystem.
///
/// The loader is kept so a test can read its own log: `snapshot.provider_reads`
/// counts **memo misses**, which a memo guarantees to be zero on a repeat
/// query — a vacuous assertion. [`MemLoaderIo::read_count`] counts what
/// actually reached the provider, including a direct `LoaderIo` read that
/// bypasses the snapshot entirely, so it is the one that can fail.
struct Fixture {
    host: AnalysisHost,
    io: Arc<MemLoaderIo>,
}

impl Fixture {
    fn with_page(text: &str) -> Fixture {
        Self::with_page_in(fixture_disk(Some(text)), text)
    }

    fn with_page_in(io: Arc<MemLoaderIo>, text: &str) -> Fixture {
        let mut host = host_with(project(), io.clone());
        host.open(document_for(PAGE, text));
        Fixture { host, io }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

/// The hermetic "disk": the imported package plus, when given, the page.
fn fixture_disk(page: Option<&str>) -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(KIT, KIT_TEXT.to_string());
    if let Some(text) = page {
        io.add_file(PAGE, text.to_string());
    }
    io
}

/// The sibling module the object/class parity fixtures import
/// `T` from. It sits in the page's own directory as a real file, so the
/// relative specifier resolves and the comparison below sees the declaration
/// stage's answer alone — no resolution report to filter out.
const MODULE: &str = "/unused-import/project/entry/src/main/ets/pages/m.ets";
const MODULE_TEXT: &str = "export const T: number = 1;\n";

/// A page that imports `T` from `./m`, with the module published beside it.
fn import_fixture(source: &str) -> Fixture {
    let io = fixture_disk(Some(source));
    io.add_file(MODULE, MODULE_TEXT.to_string());
    Fixture::with_page_in(io, source)
}

/// The object-literal source and its class-method equivalent for the member
/// text `member`: the two differ **only** in the shape that owns the method
/// body, which is what makes their answers comparable.
fn object_and_class(member: &str) -> (String, String) {
    (
        format!("import {{ T }} from './m';\nconst o = {{ {member} }};\n"),
        format!("import {{ T }} from './m';\nclass C {{ {member} }}\n"),
    )
}

// ---------------------------------------------------------------- success

/// The issue's repro, verbatim: exactly one warning, anchored on the local
/// `UIAbility` token, with the used `Want` silent.
#[test]
fn the_repro_reports_only_the_unused_binding_on_its_own_token() {
    let reported = reported(REPRO);
    assert_eq!(
        reported.len(),
        1,
        "one dead binding, one warning: {:?}",
        show(REPRO)
    );
    assert_eq!(reported[0].0, span_of(REPRO, "UIAbility", 0));
    assert_eq!(reported[0].1, "UIAbility");

    let diagnostics = rule(REPRO);
    assert_eq!(diagnostics[0].code, DiagnosticCode::DeclarationUnusedImport);
    assert_eq!(diagnostics[0].severity, Severity::Warning);
    assert_eq!(diagnostics[0].code.number(), 6133);
    assert_eq!(
        diagnostics[0].message,
        "'UIAbility' is declared but its value is never read."
    );
    // The message names the *local* binding, and the warning never covers the
    // whole clause.
    assert!(
        !diagnostics[0]
            .range
            .contains(span_of(REPRO, "Want", 0).start()),
        "the report must not spill onto the used sibling specifier"
    );
}

/// Every clause shape, with a read: silent.
#[test]
fn a_used_binding_of_every_clause_shape_is_silent() {
    for (label, source) in [
        (
            "default value",
            "import Alpha from 'm';\nlet a = new Alpha();\n",
        ),
        ("named value", "import { Beta } from 'm';\nlet a = Beta;\n"),
        ("aliased value", "import { C as D } from 'm';\nlet a = D;\n"),
        ("namespace", "import * as ns from 'm';\nlet a = ns.Foo;\n"),
        ("type-only", "import type { T } from 'm';\nlet a: T = 1;\n"),
        (
            "inline type element",
            "import { type T } from 'm';\nlet a: T = 1;\n",
        ),
    ] {
        assert_eq!(rule(source), Vec::new(), "{label}: {:?}", show(source));
    }
}

/// The kinds of occurrence a use can be: a value read, a type-annotation read,
/// a qualified namespace read, a local re-export, a decorator, a heritage
/// callee, a shorthand property, a call's type argument.
#[test]
fn every_shape_of_use_clears_the_binding() {
    for (label, source) in [
        (
            "value read",
            "import { ns } from 'm';\nlet a = ns;\nlet b = ns.Foo;\nlet c = f(ns);\n",
        ),
        (
            "type annotation",
            "import { ns } from 'm';\nlet a: ns.Base = 1;\ntype Q = ns.Base;\n",
        ),
        (
            "qualified namespace",
            "import { ns } from 'm';\nlet a = ns.Foo.bar;\n",
        ),
        (
            "local export",
            "import { Foo } from 'm';\nexport { Foo };\n",
        ),
        (
            "local export with alias",
            "import { Foo } from 'm';\nexport { Foo as Bar };\n",
        ),
        (
            "decorator",
            "import { Entry } from 'm';\n@Entry\nclass C {}\n",
        ),
        (
            "method decorator",
            "import { Entry } from 'm';\nclass C { @Entry() m() {} }\n",
        ),
        (
            "heritage callee",
            "import { Base } from 'm';\nclass C extends Base {}\n",
        ),
        (
            "type argument",
            "import { T } from 'm';\nlet a = f<T>(1);\n",
        ),
        (
            "shorthand property",
            "import { ns } from 'm';\nlet a = { ns };\n",
        ),
        (
            "property value",
            "import { ns } from 'm';\nlet a = { key: ns };\n",
        ),
        ("template", "import { ns } from 'm';\nlet a = `${ns}`;\n"),
    ] {
        assert_eq!(rule(source), Vec::new(), "{label}: {:?}", show(source));
    }
}

/// A decorator on a **class or struct method** is a read of the decorator's
/// value, and so is a binding read from the decorator's
/// **argument list**.
///
/// The converged classifier answers `Reference` for a decorator name before
/// any declaration arm runs, so a method's `@T` clears the import. Before the
/// convergence the diagnostic's own `decorator_read` recognised a decorator
/// only when its declaration node still carried the literal `function`
/// keyword — which a method header has not — so
/// `import { T } from './m'; class C { @T() m() {} }` reported TS 6133 at
/// `origin/main` while `@T() function f() {}` was already clear. The change is
/// deliberate and is the **only** diagnostic verdict the convergence moved:
/// `@T()` is a use of `T`, and the pins beside it keep the neighbouring shapes
/// honest.
///
/// The argument-list cases used to be the **residual** this test pinned:
/// `class C { @Dec(T) m() {} }` reported TS 6133, because a member declaration
/// keeps its decorators as flat tokens and the method header had no `function`
/// boundary for the prefix to end at, so the argument was a declaration. Issue
///  reads that prefix through the shared decorator-boundary view in
/// `analysis::syntax_role`, which moved the verdict to a read — the
/// declaration-shaped neighbours below are still refused.
#[test]
fn a_method_decorator_reads_its_binding() {
    for (label, body) in [
        ("class method", "class C { @T() m() {} }"),
        ("class field", "class C { @T() p = 1; }"),
        ("class getter", "class C { @T() get g() { return 1; } }"),
        ("struct method", "@Component struct S { @T() build() {} }"),
        ("class", "@T() class C {}"),
        ("function", "@T() function f() {}"),
        ("method decorator argument", "class C { @Dec(T) m() {} }"),
        ("field decorator argument", "class C { @Dec(T) p = 1; }"),
        (
            "struct method decorator argument",
            "@Component struct S { @StorageLink(T) build() {} }",
        ),
    ] {
        assert_clears(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
    for (label, body) in [
        ("method name", "class C { T() {} }"),
        ("field name", "class C { T = 1; }"),
        ("decorator member name", "class C { @dec.T() m() {} }"),
        (
            "decorator argument object key",
            "class C { @Dec({ T: 1 }) m() {} }",
        ),
        (
            "decorator argument member name",
            "class C { @Dec(other.T) m() {} }",
        ),
    ] {
        assert_reports(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
}

/// ****: a member declaration's decorator **argument list** is an
/// expression position, so a binding read there is a use.
///
/// The parser keeps a decorator — and every token of its argument list — as a
/// flat run directly on the declaration node (`parse_decorators`), and the
/// `FieldDeclaration` arm answered `Declaration` for all of them, so
/// `@StorageLink(SONG_KEY) playState: number = 1` left the imported
/// `SONG_KEY` reported as never read (TS 6133) although the argument reads it.
/// A *method* decorator's argument fell through to `Undecidable`, with the
/// same verdict.
///
/// The reader now takes the declaration's **decorator prefix** — the boundary
/// the parser's own `@name ( … )` shape defines — as an expression position and
/// reads it with the shared flat-run reader: a member after `.` stays a member,
/// a `name:` argument key stays a declaration, and the decorated declaration's
/// own tokens are untouched. The negative controls next door pin that no wider
/// "every token of the declaration is a read" rule crept in.
#[test]
fn a_member_decorator_argument_reads_its_binding() {
    // The issue's minimal fixture, verbatim: no SDK, no module resolution.
    assert_clears(
        "the issue's minimal repro",
        concat!(
            "import { SONG_KEY } from './constants';\n",
            "@Component\n",
            "struct Play {\n",
            "  @StorageLink(SONG_KEY) playState: number = 1;\n",
            "}\n",
        ),
    );

    for (label, body) in [
        ("class field", "class C { @StorageLink(T) f = 1; }"),
        (
            "class field with a type",
            "class C { @Dec(T) f: number = 1; }",
        ),
        ("optional field", "class C { @Dec(T) f?: number; }"),
        ("static field", "class C { @Dec(T) static f = 1; }"),
        ("initialized field", "class C { @Dec(T) f = T; }"),
        ("class method", "class C { @Dec(T) m() {} }"),
        (
            "method with parameters",
            "class C { @Dec(T) m(a: number) {} }",
        ),
        ("getter", "class C { @Dec(T) get g() { return 1; } }"),
        ("setter", "class C { @Dec(T) set s(v: number) {} }"),
        (
            "struct field",
            "@Component struct S { @StorageLink(T) f: number = 1; }",
        ),
        (
            "struct method",
            "@Component struct S { @StorageLink(T) build() {} }",
        ),
        ("two decorators", "class C { @A(x) @B(T) f = 1; }"),
        ("three decorators", "class C { @A(x) @B(y) @C(T) f = 1; }"),
        ("argument list first", "class C { @Dec(T) @Other m() {} }"),
        ("nested call argument", "class C { @Dec(wrap(T)) f = 1; }"),
        (
            "doubly nested call argument",
            "class C { @Dec(wrap(inner(T))) f = 1; }",
        ),
        ("object literal value", "class C { @Dec({key: T}) f = 1; }"),
        ("shorthand property", "class C { @Dec({T}) f = 1; }"),
        ("computed key", "class C { @Dec({[T]: 1}) f = 1; }"),
        (
            "conditional argument",
            "class C { @Dec(ready ? T : other) f = 1; }",
        ),
        ("index argument", "class C { @Dec(values[T]) f = 1; }"),
        ("call argument", "class C { @Dec(fn(T)) f = 1; }"),
        ("type argument", "class C { @Dec(fn<T>()) f = 1; }"),
        ("template interpolation", "class C { @Dec(`${T}`) f = 1; }"),
    ] {
        assert_clears(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }

    // A qualified receiver reads its **qualifier**: `ns` is the use and `T`
    // after the `.` is a member of it.
    assert_clears(
        "qualified receiver",
        "import { ns } from './m';\nclass C { @Dec(ns.T) f = 1; }\n",
    );
}

/// The negative controls for the decorator-prefix boundary: no token *outside*
/// the prefix, and nothing inside it that the shared flat-run reader refuses,
/// may clear a same-spelled import.
///
/// These are the shapes a "every `FieldDeclaration` token is a reference" rule
/// would have broken: the field or method name, an argument's object key, a
/// qualified member name, a string literal, and the declaration's own type
/// annotation. Each is pinned against the same spelling the decorator reads.
#[test]
fn a_member_decorator_argument_does_not_widen_the_reads() {
    for (label, body) in [
        ("field name", "class C { @Dec(x) T = 1; }"),
        (
            "field name with a type",
            "class C { @Dec(x) T: number = 1; }",
        ),
        ("method name", "class C { @Dec(x) T() {} }"),
        ("getter name", "class C { @Dec(x) get T() { return 1; } }"),
        ("object key argument", "class C { @Dec({T: 1}) f = 1; }"),
        (
            "nested object key argument",
            "class C { @Dec(wrap({T: 1})) f = 1; }",
        ),
        (
            "qualified member argument",
            "class C { @Dec(other.T) f = 1; }",
        ),
        (
            "optional qualified member argument",
            "class C { @Dec(other?.T) f = 1; }",
        ),
        ("string argument", "class C { @Watch('T') f = 1; }"),
        (
            "computed member key",
            "class C { @Dec({[other.T]: 1}) f = 1; }",
        ),
        ("function name", "@Dec(x) function T() {}"),
        ("class name", "@Dec(x) class T {}"),
        ("struct name", "@Dec(x) struct T {}"),
        ("enum member name", "@Dec(x) enum E { T = 1 }"),
        ("type alias name", "@Dec(x) type T = number;"),
        ("interface name", "@Dec(x) interface T {}"),
        ("namespace name", "@Dec(x) namespace T {}"),
    ] {
        assert_reports(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }

    // Only the *controlling* name clears: a file with a read and a dead binding
    // reports exactly the dead one, on its own token.
    let source = concat!(
        "import { Read, Dead } from './m';\n",
        "class C {\n",
        "  @Dec(Read) first = 1;\n",
        "  @Dec(other.Dead) second = 2;\n",
        "}\n",
    );
    assert_eq!(
        reported(source),
        vec![(span_of(source, "Dead", 0), "Dead".to_string())],
        "the read clears and the member name does not: {:?}",
        show(source)
    );
}

/// Identity survives the new read: a same-named local still shadows, and a
/// module-level redeclaration still leaves the import unused.
#[test]
fn a_member_decorator_argument_keeps_binding_identity() {
    // A local in the decorated method's body is what its own read resolves to,
    // so the argument's read is the only thing that could clear the import —
    // and here there is none.
    assert_reports(
        "local shadow in the decorated body",
        "import { T } from './m';\nclass C { @Dec(x) m() { let T = 1; return T; } }\n",
    );
    // A module-level sibling redeclaration keeps the import unused even though
    // the decorator argument spells its name.
    assert_reports(
        "module-level redeclaration",
        "import { T } from './m';\nlet T = 1;\nclass C { @Dec(T) f = 1; }\n",
    );
    // The argument's read is real when nothing shadows it.
    assert_clears(
        "no shadow",
        "import { T } from './m';\nclass C { @Dec(T) f = 1; }\n",
    );
}

/// The failure path: a decorator whose argument list never closes is not a
/// proven expression position, so its run is left to the declaration's own
/// conservative answer and the warning stays (fail closed).
///
/// The first shape keeps the damaged decorator on a member declaration; the
/// parser's `skip_balanced` recovery hands the rest of the body back as flat
/// tokens on the class declaration, which are now `Undecidable` rather than
/// reads. In both cases the rule answers deterministically, the CST stays
/// lossless, and the parser's own syntax error is still the file's report.
#[test]
fn a_damaged_decorator_prefix_fails_closed() {
    for (label, source) in [
        (
            "unterminated argument list on a member",
            "import { T } from './m';\nclass C {\n  @A({k: 1}\n  @B(T) f = 1;\n}\n",
        ),
        (
            "unterminated argument list swallowing the body",
            "import { T } from './m';\nclass C { @A(T f = 1; }\n",
        ),
        (
            "unterminated argument list at end of file",
            "import { T } from './m';\nclass C { @A(T",
        ),
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        assert_eq!(
            parsed.green.text(),
            source,
            "{label}: the CST stays lossless"
        );
        // The rule answers, deterministically, and never invents a use for a
        // run the boundary could not close.
        assert_eq!(
            rule_names(source),
            vec!["T".to_string()],
            "{label}: the damaged run does not clear the binding: {:?}",
            show(source)
        );
        assert_eq!(
            rule_names(source),
            rule_names(source),
            "{label}: the answer is deterministic"
        );
    }

    // The parser's own report is untouched beside the rule's answer.
    use arkts_lsp::syntax::error::SyntaxErrorKind;

    let source = "import { T } from './m';\nclass C {\n  @A({k: 1}\n  @B(T) f = 1;\n}\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert_eq!(
        parsed
            .errors
            .iter()
            .filter(|error| error.kind == Some(SyntaxErrorKind::MissingParen))
            .count(),
        1,
        "the missing closing delimiter is still reported: {:?}",
        parsed.errors
    );
}

/// The decorator-argument read reaches **every** consumer: the LSP pull and
/// both `hapx check` profiles that run the declaration stage agree with the
/// rule, and the syntax profile never publishes a semantic warning for it.
#[test]
fn a_member_decorator_argument_reaches_every_entry() {
    let read = concat!(
        "import { T } from './m';\n",
        "@Component\n",
        "struct Play {\n",
        "  @StorageLink(T) playState: number = 1;\n",
        "  @Watch('playState') @StorageLink(T) other?: number;\n",
        "}\n",
    );
    for entry in unused_through_every_entry(read) {
        assert!(
            entry.is_empty(),
            "the decorator arguments clear through every entry: {entry:?}"
        );
    }

    let dead = concat!(
        "import { T } from './m';\n",
        "@Component\n",
        "struct Play {\n",
        "  @StorageLink(other) playState: number = 1;\n",
        "}\n",
    );
    let anchor = span_of(dead, "T", 0);
    for entry in unused_through_every_entry(dead) {
        assert_eq!(
            entry,
            vec![(6133, Severity::Warning, anchor)],
            "an unread binding is still reported, on its own token"
        );
    }

    let fixture = import_fixture(dead);
    let snapshot = fixture.snapshot();
    let file_id = snapshot.file_id(&uri(PAGE)).expect("interned");
    let syntax = check_diagnostics(&snapshot, file_id, CheckProfile::SyntaxOnly);
    assert!(
        unused_warnings(&syntax).is_empty(),
        "the syntax profile does not reach the declaration stage: {:?}",
        codes(&syntax)
    );
}

/// Nothing stale survives the new read: the verdict follows the text across an
/// edit that removes the read and one that restores it, and it survives a
/// save-and-close and a host rebuilt over the same inputs.
#[test]
fn a_member_decorator_argument_read_follows_the_edit() {
    let dead = "import { T } from './m';\nclass C { @Dec(other) f = 1; }\n";
    let read = "import { T } from './m';\nclass C { @Dec(T) f = 1; }\n";
    let anchor = span_of(dead, "T", 0);

    let io = fixture_disk(Some(dead));
    io.add_file(MODULE, MODULE_TEXT.to_string());
    let mut host = host_with(project(), io.clone());
    host.open(document_for(PAGE, dead));
    assert_eq!(
        warning_shapes(&internal_diagnostics(&host.snapshot(), &uri(PAGE))),
        vec![(6133, Severity::Warning, anchor)]
    );

    // The edit that reads the binding clears the warning in the same session.
    host.open(document_for(PAGE, read));
    assert!(
        unused_warnings(&internal_diagnostics(&host.snapshot(), &uri(PAGE))).is_empty(),
        "the warning leaves as soon as the decorator argument reads the binding"
    );

    // ...and the edit that drops the read brings it back, on the same anchor.
    host.open(document_for(PAGE, dead));
    assert_eq!(
        warning_shapes(&internal_diagnostics(&host.snapshot(), &uri(PAGE))),
        vec![(6133, Severity::Warning, anchor)]
    );

    // A saved-and-closed file is still a check target with the same answer.
    host.save(&uri(PAGE));
    host.close(&uri(PAGE));
    let after_close = host.snapshot();
    let closed_id = after_close.file_id(&uri(PAGE)).expect("still interned");
    assert!(
        unused_warnings(&internal_diagnostics(&after_close, &uri(PAGE))).is_empty(),
        "a closed buffer is not an LSP diagnostic target"
    );
    assert_eq!(
        warning_shapes(&check_diagnostics(
            &after_close,
            closed_id,
            CheckProfile::Full
        )),
        vec![(6133, Severity::Warning, anchor)]
    );

    // A rebuilt host over the same disk sees exactly the same thing.
    let mut rebuilt = host_with(project(), io);
    rebuilt.preload_project();
    let rebuilt_id = rebuilt
        .snapshot()
        .file_id(&uri(PAGE))
        .expect("interned by the preload");
    assert_eq!(
        warning_shapes(&check_diagnostics(
            &rebuilt.snapshot(),
            rebuilt_id,
            CheckProfile::Full
        )),
        vec![(6133, Severity::Warning, anchor)]
    );
}

/// The read stays a single pass over the declaration's own tokens: a long
/// decorator argument list is answered like any other, with the read on its
/// last argument. The behaviour is asserted; the timing is printed only, for
/// the same reason as `a_large_object_literal_is_answered_at_scale`.
#[test]
fn a_long_member_decorator_argument_list_is_answered_at_scale() {
    for arguments in [200usize, 400, 800] {
        let mut source = String::from("import { T } from './m';\nclass C {\n  @Dec(");
        for index in 0..arguments {
            if index > 0 {
                source.push_str(", ");
            }
            source.push_str(&format!("arg{index}"));
        }
        source.push_str(", T) f = 1;\n}\n");
        let started = std::time::Instant::now();
        assert_clears(&format!("{arguments} decorator arguments"), &source);
        eprintln!(
            "{arguments:>4} decorator arguments: rule={}ms",
            started.elapsed().as_millis()
        );
    }
}

// --------------------------------------------------------------- boundary

/// Every clause shape, with no read: one warning each, on the local token.
#[test]
fn an_unused_binding_of_every_clause_shape_is_reported() {
    for (label, source, name) in [
        ("default", "import Alpha from 'm';\nlet a = 1;\n", "Alpha"),
        ("named", "import { Beta } from 'm';\nlet a = 1;\n", "Beta"),
        ("alias", "import { C as D } from 'm';\nlet a = 1;\n", "D"),
        ("namespace", "import * as ns from 'm';\nlet a = 1;\n", "ns"),
        (
            "type-only clause",
            "import type { T } from 'm';\nlet a = 1;\n",
            "T",
        ),
        (
            "type-only default",
            "import type T from 'm';\nlet a = 1;\n",
            "T",
        ),
        (
            "inline type element",
            "import { type T, U } from 'm';\nlet a = U;\n",
            "T",
        ),
    ] {
        let reported = reported(source);
        assert_eq!(
            reported.len(),
            1,
            "{label}: one unused binding, one warning: {:?}",
            show(source)
        );
        assert_eq!(reported[0].1, name, "{label}: the local binding is named");
        assert_eq!(reported[0].0, span_of(source, name, 0), "{label}");
    }
}

/// An aliased clause is judged by its **local** name only: the imported-name
/// token is the target's name, not a use of the alias, and a use of that
/// imported name is not a use of `B`.
#[test]
fn an_aliased_clause_is_judged_by_the_local_name_alone() {
    let alias_only = "import { A as B } from 'm';\nlet a = 1;\n";
    assert_eq!(reported(alias_only)[0].1, "B");
    // `A` is not a binding of this file: using it does not clear `B`.
    let imported_name_used = "import { A as B } from 'm';\nlet a = A;\n";
    assert_eq!(
        reported(imported_name_used),
        vec![(span_of(imported_name_used, "B", 0), "B".to_string())]
    );
    // ...and the local alias clears it.
    assert!(rule("import { A as B } from 'm';\nlet a = B;\n").is_empty());
}

/// Mixed specifiers in one clause: each unused binding is its own warning, in
/// source order, and a used sibling is never reported.
#[test]
fn a_mixed_clause_reports_each_unused_specifier_separately() {
    let source = "import Alpha, { Beta, Gamma as Delta, Epsilon } from 'm';\n\
                  let a = Alpha;\n\
                  let b: Gamma = 1;\n\
                  let c = Epsilon;\n";
    let reported = reported(source);
    assert_eq!(
        reported,
        vec![
            (span_of(source, "Beta", 0), "Beta".to_string()),
            (span_of(source, "Delta", 0), "Delta".to_string()),
        ],
        "the two dead bindings of a four-specifier clause, in source order: {:?}",
        show(source)
    );
    assert_eq!(
        rule(source)
            .iter()
            .map(|diagnostic| diagnostic.code.number())
            .collect::<Vec<_>>(),
        vec![6133, 6133],
        "two reports, never one per clause"
    );
}

/// The clause edges the module's "What this rule cannot decide" writes down,
/// pinned so a change to the clause reader cannot move them silently.
///
/// One of them corrects the review of this PR: a destructuring-assignment
/// target is **not** a write-only edge. `({ T } = o)`, `[T] = a` and
/// `({ ...T } = o)` are ordinary references to a binding that must already
/// exist (TypeScript reports TS 2304 when it does not), so they clear the
/// import — and the parser accepts all three with no syntax error, so the
/// "already illegal TS 2632" justification does not hold.
#[test]
fn the_clause_reader_edges_are_pinned() {
    // A specifier spelled `from` is read as a missing `}`: the clause binds
    // nothing at all, so there is nothing to report. (TypeScript rejects the
    // file outright; the rule simply has no binding to judge.)
    assert_eq!(
        rule_names("import { from } from './m';\nlet a = 1;\n"),
        Vec::<String>::new()
    );
    // A dangling `as` has no name after it, so the imported-name token becomes
    // the local alias — the import binds, and the dead binding is still dead.
    assert_eq!(
        reported("import { T as } from './m';\nlet a = 1;\n")
            .into_iter()
            .map(|(_, name)| name)
            .collect::<Vec<_>>(),
        vec!["T".to_string()],
        "a dangling `as` still binds the imported name"
    );
    // A destructuring **declaration** binds a new local of that name, so it is
    // the same shape as any other shadow: the import is still unused.
    for (label, body) in [
        ("object binding", "const { T } = source;"),
        ("array binding", "const [T] = source;"),
        ("renamed binding", "const { T: local } = source;"),
        ("rest binding", "const { ...T } = source;"),
    ] {
        assert_reports(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
    // ...and a destructuring-assignment target is a reference to the binding,
    // not a new declaration, so it clears the import. All three parse without
    // a syntax error.
    for (label, body) in [
        ("object assignment", "let o; ({ T } = o);"),
        ("array assignment", "let a; [T] = a;"),
        ("rest assignment", "let o; ({ ...T } = o);"),
        ("member assignment", "let o; ({ a: T } = o);"),
    ] {
        assert_clears(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
}

/// A side-effect import binds nothing, so it has nothing to report.
#[test]
fn a_side_effect_import_is_silent() {
    for source in [
        "import './setup';\nlet a = 1;\n",
        "import './setup';\nimport './more';\nexport const a = 1;\n",
    ] {
        assert_eq!(rule(source), Vec::new(), "{:?}", show(source));
    }
}

/// Same-spelled tokens that name something else are not uses: a member
/// position, an object-literal key, a destructuring key, a class field, an
/// interface member, a class method, a computed-free member of a struct.
#[test]
fn a_same_spelled_token_in_another_role_is_not_a_use() {
    for (label, source) in [
        (
            "member access",
            "import { UIAbility } from 'm';\nlet a = config.UIAbility;\n",
        ),
        (
            "optional member access",
            "import { UIAbility } from 'm';\nlet a = config?.UIAbility;\n",
        ),
        (
            "object literal key",
            "import { UIAbility } from 'm';\nlet a = { UIAbility: 1 };\n",
        ),
        (
            "object literal method name",
            "import { UIAbility } from 'm';\nlet a = { UIAbility() { return 1; } };\n",
        ),
        (
            "destructuring key",
            "import { UIAbility } from 'm';\nconst { UIAbility: local } = source;\n",
        ),
        (
            "class field",
            "import { UIAbility } from 'm';\nclass C { UIAbility = 1; }\n",
        ),
        (
            "class method",
            "import { UIAbility } from 'm';\nclass C { UIAbility() {} }\n",
        ),
        (
            "interface member",
            "import { UIAbility } from 'm';\ninterface I { UIAbility: number }\n",
        ),
        (
            "type literal member",
            "import { UIAbility } from 'm';\ntype T = { UIAbility: number };\n",
        ),
        (
            "label",
            "import { ns } from 'm';\nns: while (true) { break ns; }\n",
        ),
    ] {
        let reported = reported(source);
        assert_eq!(reported.len(), 1, "{label}: {:?}", show(source));
    }
}

/// Shadowing is decided by **identity**, not by spelling: a same-named
/// parameter, local, nested block, arrow parameter, catch binding or type
/// parameter resolves to itself and leaves the import unused.
#[test]
fn a_shadow_never_clears_the_warning() {
    for (label, source) in [
        (
            "parameter",
            "import { UIAbility } from 'm';\nfunction f(UIAbility: string) { return UIAbility; }\n",
        ),
        (
            "function local",
            "import { UIAbility } from 'm';\nfunction f() { const UIAbility = 1; return UIAbility; }\n",
        ),
        (
            "nested block",
            "import { UIAbility } from 'm';\nfunction f() { { let UIAbility = 1; return UIAbility; } }\n",
        ),
        (
            "arrow parameter",
            "import { UIAbility } from 'm';\nconst f = (UIAbility: number) => UIAbility;\n",
        ),
        (
            "catch binding",
            "import { UIAbility } from 'm';\ntry { g(); } catch (UIAbility) { h(UIAbility); }\n",
        ),
        (
            "type parameter",
            "import { UIAbility } from 'm';\nfunction f<UIAbility>(x: UIAbility): UIAbility { return x; }\n",
        ),
    ] {
        let reported = reported(source);
        assert_eq!(reported.len(), 1, "{label}: {:?}", show(source));
        assert_eq!(reported[0].1, "UIAbility", "{label}");
    }
}

/// A module-level **redeclaration** of an import's name is a duplicate, and
/// both rules answer it the same way.
///
/// The binder already reports the conflict (TS 3005, `duplicate declaration of
/// '…'`). This rule's half is that the import loses the name in whatever space
/// the redeclaration occupies: an occurrence in that space resolves to the
/// redeclaration and belongs to it, not to the import.
///
/// The shape that made this worth fixing is the inconsistency. `import { T };
/// let T = 1;` reported the import while `import { T }; let T = 1; T;` did
/// not — the second has an occurrence for the import to claim, and at module
/// scope `lookup_symbol` returns the first same-named symbol, which is the
/// import. The verdict depended on whether the *redeclaring* binding happened to
/// be read. Every case below now answers the same whether or not the
/// redeclaration is read.
#[test]
fn a_module_level_redeclaration_leaves_the_import_unused() {
    // A **value-space** redeclaration — the case the review found — takes the
    // value name and leaves the type name to the import, which is rule 2 (the
    // binding's own `ImportBinding::space`) applied at module scope.
    for (label, redeclaration) in [
        ("let", "let T = 1;"),
        ("var", "var T = 1;"),
        ("const", "const T = 1;"),
        ("function", "function T() {}"),
    ] {
        for (half, use_of_t) in [("unread", ""), ("read", "T;\n")] {
            assert_reports(
                &format!("{label}, {half}"),
                &format!("import {{ T }} from './m';\n{redeclaration}\n{use_of_t}"),
            );
        }
        assert_clears(
            &format!("{label}, type annotation"),
            &format!("import {{ T }} from './m';\n{redeclaration}\nlet a: T = 1;\n"),
        );
        // A second, unredeclared binding in the same clause is still judged on
        // its own.
        let sibling = format!("import {{ T, U }} from './m';\n{redeclaration}\nlet a = U;\n");
        assert_eq!(
            reported(&sibling)
                .into_iter()
                .map(|(_, name)| name)
                .collect::<Vec<_>>(),
            vec!["T".to_string()],
            "{label}: only the redeclared binding is reported"
        );
    }
    // A redeclaration that occupies **both** spaces takes both names, so a
    // type annotation reports as well.
    for (label, redeclaration) in [
        ("class", "class T {}"),
        ("enum", "enum T { A }"),
        ("namespace", "namespace T {}"),
    ] {
        for (half, use_of_t) in [("unread", ""), ("read", "T;\n")] {
            assert_reports(
                &format!("{label}, {half}"),
                &format!("import {{ T }} from './m';\n{redeclaration}\n{use_of_t}"),
            );
        }
        assert_reports(
            &format!("{label}, type annotation"),
            &format!("import {{ T }} from './m';\n{redeclaration}\nlet a: T = 1;\n"),
        );
    }
    // A **type-only** redeclaration is the mirror image: it takes the type name
    // and leaves the value name to the import.
    for (label, redeclaration) in [
        ("interface", "interface T {}"),
        ("type", "type T = number;"),
    ] {
        assert_reports(
            &format!("{label}, type annotation"),
            &format!("import {{ T }} from './m';\n{redeclaration}\nlet a: T = 1;\n"),
        );
        assert_clears(
            &format!("{label}, value read"),
            &format!("import {{ T }} from './m';\n{redeclaration}\nT;\n"),
        );
    }
    // The binder's own answer is untouched: the conflict is still its 3005.
    let source = "import { UIAbility } from 'm';\nfunction UIAbility() {}\nUIAbility();\n";
    let parsed = parse_with_config(source, ParseConfig::default());
    let scope = bind_parsed(&parsed);
    let binder_errors = scope
        .errors
        .iter()
        .map(|error| error.code.number())
        .collect::<Vec<_>>();
    assert!(
        binder_errors.contains(&3005),
        "the binder reports the duplicate name: {binder_errors:?}"
    );
    assert_reports_binding("UIAbility", "duplicate module declaration", source);

    // A `type`-only import binds `TYPE` alone, so it is decided the same way
    // against a redeclaration in that space.
    assert_clears(
        "type-only import beside a value redeclaration",
        "import type { T } from './m';\nconst T = 1;\nlet a: T = 1;\n",
    );
    assert_reports(
        "type-only import beside a type redeclaration",
        "import type { T } from './m';\ninterface T {}\nlet a: T = 1;\n",
    );
}

/// The clause's own tokens are never its own use: the alias token *is* the
/// binding, and a re-export specifier declares a new name rather than reading
/// the local one.
#[test]
fn the_import_clause_and_a_re_export_declare_rather_than_read() {
    for (label, source) in [
        (
            "bare re-export",
            "import { Foo } from 'm';\nexport { Foo } from 'm';\n",
        ),
        (
            "star re-export alias",
            "import { Foo } from 'm';\nexport * as Foo from 'm';\n",
        ),
    ] {
        let reported = reported(source);
        assert_eq!(reported.len(), 1, "{label}: {:?}", show(source));
        assert_eq!(reported[0].1, "Foo", "{label}");
    }
}

/// An ordinary clause binds `VALUE | TYPE`, so either space reads it; a
/// `type`-modified clause binds `TYPE` only, so a value position does not.
#[test]
fn a_type_only_binding_is_read_from_a_type_position_only() {
    // The ordinary clause: a value read is enough.
    assert!(rule("import { T } from 'm';\nlet a = T;\n").is_empty());
    assert!(rule("import { T } from 'm';\nlet a: T = 1;\n").is_empty());
    // The type-only clause: only the type position reads it. The value use is
    // the type stage's TS 2693, not a use.
    assert!(rule("import type { T } from 'm';\nlet a = T;\n").len() == 1);
    assert!(rule("import type { T } from 'm';\nlet a: T = 1;\n").is_empty());
    // An inline `type` element narrows that element alone.
    assert!(rule("import { type T, U } from 'm';\nlet a = T;\nlet b = U;\n").len() == 1);
    assert!(rule("import { type T, U } from 'm';\nlet a: T = 1;\nlet b = U;\n").is_empty());
}

// ---------------------------------------------------------------- failure

/// Damaged input answers without a panic: an unresolved module, a clause the
/// parser could not read, and a truncated clause.
#[test]
fn damaged_input_is_answered_without_a_panic() {
    for (label, source) in [
        (
            "unresolved module",
            "import { ns } from '@kit.Nonexistent';\nlet a = 1;\n",
        ),
        ("malformed clause", "import { from 'm';\nlet a = 1;\n"),
        ("truncated clause", "import { ns"),
        ("truncated named", "import { ns, "),
        ("empty clause", "import {}\nlet a = 1;\n"),
        ("keyword only", "import\n"),
        ("unterminated after the specifier", "import { ns } from\n"),
        (
            "namespace with no alias",
            "import * from 'm';\nlet a = 1;\n",
        ),
    ] {
        // The claim is totality: the rule answers, deterministically, for
        // every damaged shape instead of panicking or looping.
        let first = show(source);
        let second = show(source);
        assert_eq!(first, second, "{label}: the answer is deterministic");
    }
    // A clause the reader cannot parse binds nothing: the rule reports
    // nothing rather than guessing (fail closed).
    assert!(rule("import { from 'm';\nlet a = 1;\n").is_empty());
    assert!(rule("import\n").is_empty());
    // A truncated clause still binds the names it *did* read, so the warning
    // survives the damage and stays anchored on the token it saw.
    for source in ["import { ns", "import { ns, "] {
        let reported = reported(source);
        assert_eq!(reported.len(), 1, "{source:?}: {:?}", show(source));
        assert_eq!(reported[0].1, "ns");
    }
    // An unresolved module does not hide the unused binding — that is the
    // resolution stage's separate report, and both reach the report.
    assert_eq!(
        reported("import { ns } from '@kit.Nonexistent';\nlet a = 1;\n").len(),
        1
    );
}

/// The rule adds to the report; it never replaces a stage that was already
/// reporting. A file with an assignment type error, an unresolved import and
/// an unused import binding carries all three.
#[test]
fn the_rule_adds_to_the_existing_diagnostics_and_replaces_none() {
    let source = "import { ns } from './missing';\nconst broken: number = 'text';\nbroken;\n";
    let fixture = Fixture::with_page(source);
    let snapshot = fixture.snapshot();
    let found = codes(&internal_diagnostics(&snapshot, &uri(PAGE)));
    // 4002 (missing target), 6133 (unused import) and 2322 (not assignable),
    // in the pipeline's own order: every stage keeps its own report.
    assert_eq!(found, vec![4002, 6133, 2322], "nothing overwrote anything");
}

// -------------------------------------------------------------- pipeline

/// The rule is a **declaration-stage** diagnostic: `--profile syntax` never
/// runs it, `semantic` and `full` both do, with the same code and range.
#[test]
fn the_profile_gate_runs_the_rule_from_semantic_onward() {
    let fixture = Fixture::with_page(REPRO);
    let snapshot = fixture.snapshot();
    let file_id = snapshot.file_id(&uri(PAGE)).expect("interned");

    let syntax = check_diagnostics(&snapshot, file_id, CheckProfile::SyntaxOnly);
    assert!(
        unused_warnings(&syntax).is_empty(),
        "the syntax profile does not reach the declaration stage: {:?}",
        codes(&syntax)
    );
    for profile in [CheckProfile::Semantic, CheckProfile::Full] {
        let diagnostics = check_diagnostics(&snapshot, file_id, profile);
        let warnings = unused_warnings(&diagnostics);
        assert_eq!(warnings.len(), 1, "{profile:?} reports the warning");
        assert_eq!(warnings[0].severity, Severity::Warning);
        assert_eq!(
            warning_shapes(&diagnostics),
            vec![(6133, Severity::Warning, span_of(REPRO, "UIAbility", 0))],
            "{profile:?}: code, severity and the binding-token anchor"
        );
    }
}

/// The LSP projection is the pipeline's code, severity and range, converted to
/// UTF-16 — the same answer `hapx check` prints, not a second rule.
///
/// The comparison below used to compare `check_diagnostics(.., Full)` with
/// itself, which cannot fail; it now compares the pipeline against the **rule's
/// own output over the same file**, computed through a different path (parse →
/// bind → rule, with no pipeline and no snapshot at all).
#[test]
fn the_lsp_document_diagnostics_are_the_pipeline_answer_in_utf16() {
    let fixture = Fixture::with_page(REPRO);
    let snapshot = fixture.snapshot();
    let document = snapshot.document(&uri(PAGE)).expect("open document");
    let internal = internal_diagnostics(&snapshot, &uri(PAGE));
    let warnings = unused_warnings(&internal);
    assert_eq!(
        warnings.len(),
        1,
        "the projection carries the pipeline's warning"
    );

    let file_id = snapshot.file_id(&uri(PAGE)).expect("interned");
    let check = check_diagnostics(&snapshot, file_id, CheckProfile::Full);
    // The independent path: no snapshot, no pipeline, no LSP adapter.
    let reparsed = parse_with_config(REPRO, ParseConfig::default());
    let direct = unused_import_diagnostics(&reparsed.green, &bind_parsed(&reparsed));
    assert_eq!(
        warning_shapes(&internal),
        warning_shapes(&check),
        "the LSP pull and `hapx check --profile full` are one rule"
    );
    assert_eq!(
        warning_shapes(&internal),
        warning_shapes(&direct),
        "and both are the rule itself, computed without the pipeline"
    );

    let lsp = to_lsp_diagnostic(document, warnings[0]);
    assert_eq!(
        lsp.code,
        Some(lsp_types::NumberOrString::Number(6133)),
        "the stable reference code survives the projection"
    );
    assert_eq!(lsp.severity, Some(lsp_types::DiagnosticSeverity::WARNING));
    assert_eq!(lsp.message, warnings[0].message);
    // `UIAbility` sits on line 0 at UTF-16 character 15, nine characters long.
    assert_eq!(lsp.range.start.line, 0);
    assert_eq!(lsp.range.start.character, 15);
    assert_eq!(lsp.range.end.line, 0);
    assert_eq!(lsp.range.end.character, 24);
}

/// The UTF-16 projection is a **conversion**, and this is the case that can
/// tell it apart from the byte range it is handed.
///
/// The repro's binding is ASCII, so its byte column and its UTF-16 column are
/// the same number and a projection that forgot to convert would still pass the
/// test above. This page puts a CJK comment *before* the binding on the same
/// line — two characters, six bytes, two UTF-16 code units. The expected column
/// is computed here by walking the line's characters, independently of the
/// projection.
#[test]
fn the_utf16_projection_measures_the_binding_in_code_units() {
    let source =
        "import { /* \u{6ce8}\u{91ca} */ UIAbility } from \"@kit.AbilityKit\";\nlet a = 1;\n";
    let fixture = Fixture::with_page(source);
    let snapshot = fixture.snapshot();
    let document = snapshot.document(&uri(PAGE)).expect("open document");
    let internal = internal_diagnostics(&snapshot, &uri(PAGE));
    let warnings = unused_warnings(&internal);
    assert_eq!(warnings.len(), 1, "one dead binding: {:?}", source);
    assert_eq!(
        warnings[0].message,
        "'UIAbility' is declared but its value is never read."
    );

    let line = source.lines().next().expect("a first line");
    let byte_start = usize::from(warnings[0].range.start());
    let expected = line[..byte_start].encode_utf16().count() as u32;
    assert_ne!(
        expected, byte_start as u32,
        "the fixture is only meaningful while bytes and UTF-16 units differ"
    );

    let lsp = to_lsp_diagnostic(document, warnings[0]);
    assert_eq!(lsp.range.start.line, 0);
    assert_eq!(
        lsp.range.start.character, expected,
        "the projection reports UTF-16 units, not bytes"
    );
    assert_eq!(lsp.range.end.character, expected + "UIAbility".len() as u32);
    // ...and the byte range the pipeline published is the one the source
    // actually contains, so the two are the same anchor in two units.
    assert_eq!(
        &source[byte_start..byte_start + "UIAbility".len()],
        "UIAbility"
    );
}

// --------------------------------- object-literal method body

/// The declaration-stage 6133 answer for `source` through each real pipeline
/// entry, in the order the parity assertions read them: the LSP projection,
/// `hapx check --profile semantic`, and `--profile full`.
///
/// The three entries are the pipeline paths a user actually sees — the editor
/// pull and the two check profiles that run the declaration stage — so a shape
/// that only the rule function gets right cannot pass this.
fn unused_through_every_entry(source: &str) -> [Vec<(u32, Severity, TextRange)>; 3] {
    let fixture = import_fixture(source);
    let snapshot = fixture.snapshot();
    let file_id = snapshot.file_id(&uri(PAGE)).expect("interned");
    [
        warning_shapes(&internal_diagnostics(&snapshot, &uri(PAGE))),
        warning_shapes(&check_diagnostics(
            &snapshot,
            file_id,
            CheckProfile::Semantic,
        )),
        warning_shapes(&check_diagnostics(&snapshot, file_id, CheckProfile::Full)),
    ]
}

/// Assert the object-literal method body and its class equivalent reach the
/// same 6133 conclusion through **every** pipeline entry, and that the object
/// half is exactly `reports` — the warning on the import binding token, or
/// nothing at all.
///
/// The class half is the compiler's own anchoring shape (the rule was written
/// for it), so comparing the two is the parity claim; the class half's answer
/// is checked through the same helper path, not against a stored expectation,
/// so neither shape can drift alone.
fn assert_object_class_parity(label: &str, object: &str, class: &str, reports: bool) {
    let anchor = span_of(object, "T", 0);
    // The anchor is the **import binding** token — the `T` in the clause on
    // the first line, not the shadow that shares its spelling. Without this
    // guard a verdict anchored on the body's own `T` would still pass.
    assert_eq!(
        &object[usize::from(anchor.start())..usize::from(anchor.end())],
        "T",
        "{label}: the fixture's first whole-word `T` is the import binding"
    );
    assert!(
        usize::from(anchor.start()) < object.find('\n').expect("an import line"),
        "{label}: the anchor must be on the import clause's lines"
    );
    let expected: Vec<(u32, Severity, TextRange)> = if reports {
        vec![(6133, Severity::Warning, anchor)]
    } else {
        Vec::new()
    };

    let object_answer = unused_through_every_entry(object);
    let class_answer = unused_through_every_entry(class);
    for (index, entry) in ["lsp", "semantic", "full"].into_iter().enumerate() {
        assert_eq!(
            object_answer[index], class_answer[index],
            "{label}: the object-literal method body and the class method must agree through the {entry} entry"
        );
        assert_eq!(
            object_answer[index], expected,
            "{label}: the {entry} entry's 6133 conclusion for the object-literal method body"
        );
    }
}

/// ****: a same-named **local** in an object-literal method body
/// shadows by identity, so the import is still unused — and the conclusion is
/// the class method body's, through every pipeline entry.
///
/// The rule function already answered this ([`a_shadow_never_clears_the_warning`]
/// and the object-literal neighbours pin it at that layer); what was missing
/// was the pin through the projection the editor and `hapx check` publish.
#[test]
fn a_shadow_in_an_object_literal_method_body_reports_through_the_pipeline() {
    for (label, member) in [
        ("local shadow", "m() { let T = 1; return T; }"),
        (
            "nested method body",
            "m() { const inner = { n() { let T = 1; return T; } }; return inner; }",
        ),
    ] {
        let (object, class) = object_and_class(member);
        assert_object_class_parity(label, &object, &class, true);
    }
}

/// ****: a genuine `return T` inside an object-literal method body is
/// a read of the import when nothing shadows it, so 6133 clears — in the LSP
/// projection and in both check profiles, exactly as it does for the class
/// method.
#[test]
fn a_read_in_an_object_literal_method_body_clears_through_the_pipeline() {
    let (object, class) = object_and_class("m() { return T; }");
    assert_object_class_parity("genuine read", &object, &class, false);
}

/// ****: a same-named **parameter** shadows the import, so the
/// method body's `return T` reads the parameter and the import stays unused —
/// the third direction, with the class method as its parity witness.
#[test]
fn a_parameter_shadow_in_an_object_literal_method_body_reports_through_the_pipeline() {
    let (object, class) = object_and_class("m(T: number) { return T; }");
    assert_object_class_parity("parameter shadow", &object, &class, true);
}

// ------------------------------------------------- adversarial regressions
//
// The five cases below are false *positives* the first version of the rule
// produced: a real read of the binding that still reported 6133. Each test is
// one defect, and each carries the shapes that must **keep** reporting, so a
// fix that simply widens the reader reddens the same test.

/// A `typeof` operand inside type syntax reads the binding.
///
/// `NamespaceIndex` already records the operand as a **value override**, so
/// `namespace_at` correctly answers `Value` — and the structural reader then
/// had no value arm for a pure type node, so the token fell through to the
/// flat-run default and was refused.
#[test]
fn a_typeof_operand_in_type_syntax_reads_its_binding() {
    for (label, body) in [
        ("type alias", "type X = typeof T;"),
        ("qualified operand", "type X = typeof T.a;"),
        ("interface member annotation", "interface I { p: typeof T }"),
        // Controls that were already right and must stay right.
        ("type annotation", "let x: T;"),
        ("type reference", "type X = T;"),
        (
            "predicate subject",
            "function f(x: unknown): x is T { return true; }",
        ),
    ] {
        assert_clears(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
    // The member side of the same shape still names a property.
    assert_reports(
        "member inside the operand",
        "import { T } from './m';\ntype X = typeof o.T;\n",
    );
}

/// A computed object-literal key reads the binding.
///
/// `[expr]` is an ordinary expression, but the element-level reader counted
/// `[` as taking the token out of the element, so `{ [T]: 1 }` was refused.
#[test]
fn a_computed_object_literal_key_reads_its_binding() {
    for (label, body) in [
        ("computed key", "const o = { [T]: 1 };"),
        ("computed key and value", "const o = { [T]: T };"),
        ("array literal as a value", "const o = { a: [T] };"),
    ] {
        assert_clears(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
    for (label, body) in [
        ("plain key", "const o = { T: 1 };"),
        ("plain key beside a value", "const o = { a: 1, T: 2 };"),
        ("nested literal key", "const o = { a: { T: 1 } };"),
    ] {
        assert_reports(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
}

/// A qualified name in a **type** position names a property after the dot.
///
/// The type-space branch answered `!declares_name(...)` and returned, so it
/// never reached the `preceded_by_dot` guard the value branch has. Every shape
/// below therefore counted the right-hand segment of `other.T` as a read of a
/// same-named import and cleared the warning. The **first** segment is the
/// qualifier and stays a read — that is the pinned decision: `ns.Base` uses
/// `ns`, and only the segments after a dot name properties.
#[test]
fn a_qualified_type_member_does_not_read_a_same_named_import() {
    for (label, body) in [
        ("type alias", "type X = other.T;"),
        ("qualified alias", "type X = other.T.C;"),
        ("type annotation", "let x: other.T;"),
        ("qualified annotation", "let x: other.T.C;"),
        ("interface heritage", "interface I extends other.T {}"),
        ("class implements", "class C implements other.T {}"),
        ("interface member", "interface I { p: other.T }"),
        ("type literal member", "type X = { p: other.T };"),
        ("return type", "function f(): other.T { throw 0; }"),
        ("type argument", "type X = other.T<number>;"),
        ("array element", "type X = [other.T];"),
        ("union member", "type X = string | other.T;"),
        ("nested type argument", "type X = Array<other.T>;"),
    ] {
        assert_reports(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
    // The negatives the member guard must not break: the qualifier is the read,
    // and an unqualified type name is still a read.
    for (label, binding, body) in [
        ("qualified qualifier", "ns", "type X = ns.T;"),
        ("qualified qualifier, long", "ns", "type X = ns.T.C.D;"),
        ("value qualifier", "ns", "let x = ns.T;"),
        ("unqualified type", "T", "type X = T;"),
        ("type annotation", "T", "let x: T = 1;"),
        ("generic type name", "T", "let x = f<T>(1);"),
        ("typeof operand", "T", "type X = typeof T;"),
        ("typeof operand, member", "ns", "type X = typeof ns.T;"),
    ] {
        assert_clears(
            label,
            &format!("import {{ {binding} }} from './m';\n{body}\n"),
        );
    }
}

/// A mapped type's parameter and a conditional type's `infer` clause **declare**
/// a type name; the declaration is not a read of an import named like it.
///
/// Both are flat runs whose declared name the reader did not recognise, so
/// `import { K }` next to `type X = { [K in keyof O]: number }` cleared
/// itself. Only the *declaration* half is decidable here — the module's "What
/// this rule cannot decide" records the reference half the binder cannot
/// answer.
#[test]
fn a_mapped_type_parameter_and_an_infer_clause_declare_their_name() {
    for (label, binding, body) in [
        (
            "mapped parameter",
            "K",
            "type X = { [K in keyof O]: number };",
        ),
        (
            "mapped parameter, readonly",
            "K",
            "type X = { readonly [K in keyof O]: number };",
        ),
        (
            "mapped parameter, optional",
            "K",
            "type X = { [K in keyof O]?: number };",
        ),
        (
            "mapped parameter, as-clause",
            "K",
            "type X = { [K in keyof O as P]: number };",
        ),
        ("infer clause", "U", "type X = T extends infer U ? 1 : 2;"),
    ] {
        assert_reports_binding(
            binding,
            label,
            &format!("import {{ {binding} }} from './m';\n{body}\n"),
        );
    }
    // The same names used as *references* still read, and the `as` clause's
    // subject still reads: only the declaration stopped counting.
    for (label, binding, body) in [
        (
            "mapped key source",
            "O",
            "type X = { [K in keyof O]: number };",
        ),
        ("mapped subject", "O", "type X = { [K in O]: number };"),
        (
            "mapped parameter read",
            "K",
            "type X = { [J in keyof O]: K };",
        ),
        (
            "conditional check type",
            "U",
            "type X = T extends U ? 1 : 2;",
        ),
    ] {
        assert_clears(
            label,
            &format!("import {{ {binding} }} from './m';\n{body}\n"),
        );
    }
}

/// **Known limitation, pinned as it stands**: the type names a mapped type's
/// `as` clause and an `infer` clause *declare* are not symbols the binder
/// knows about, so a reference to them later in the same type still resolves to
/// a same-named import and clears the warning.
///
/// `MappedTypeParameter` binds neither the parameter nor the `as` name and
/// `InferType` binds no symbol at all, so `scope::lookup_symbol` walks past
/// them to the import. Teaching the binder those three names is a binder change
/// that would move definition/rename/highlight too, so this rule does not
/// attempt it; what it *can* decide — the declaration itself — is pinned by
/// [`a_mapped_type_parameter_and_an_infer_clause_declare_their_name`].
///
/// These are **false negatives** (a dead binding is not reported), recorded
/// here so a future binder change that fixes them reddens this test instead of
/// passing unnoticed.
#[test]
fn a_mapped_type_as_clause_and_an_infer_reference_are_documented_false_negatives() {
    for (label, binding, body) in [
        (
            "infer reference after the declaration",
            "U",
            "type X = T extends infer U ? U : never;",
        ),
        (
            "mapped as-clause name",
            "P",
            "type X = { [K in keyof O as P]: number };",
        ),
        (
            "mapped as-clause name, read back",
            "P",
            "type X = { [K in O as P]: P };",
        ),
    ] {
        assert_clears(
            label,
            &format!("import {{ {binding} }} from './m';\n{body}\n"),
        );
    }
}

/// A `for (… of …)` / `for (… in …)` **right-hand** side reads its binding.
///
/// `is_reference` had no for-header arm, so a flat for-head run fell through to
/// the "everything else" default (`preceded_by(node, index, "@")`) and refused
/// the name. `for (const y of T)` worked by accident: only a *declaration*
/// head takes the parser's structural path, so its right-hand side arrives as
/// an `IdentifierExpression` — which is why this was a shape-dependent verdict
/// rather than a rule.
#[test]
fn a_for_header_right_hand_side_reads_its_binding() {
    for (label, body) in [
        ("for-of assignment target", "let x; for (x of T) {}"),
        ("for-in assignment target", "let x; for (x in T) {}"),
        ("for-of member target", "let o; for (o.x of T) {}"),
        ("for-of declared target", "for (const y of T) {}"),
        ("for-of inline expression", "for (x of T.concat(u)) {}"),
        ("for-of nested call", "for (x of f(T, 1)) {}"),
        (
            "await for-of",
            "async function h() { for await (x of T) {} }",
        ),
        (
            "c-style condition",
            "let x; for (let i = 0; i < T.length; i++) {}",
        ),
        ("c-style update", "let x; for (let i = 0; i < n; i = T) {}"),
    ] {
        assert_clears(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
    // The left-hand side is the loop's **write** target: it assigns the name
    // every iteration and never reads it, so it must not clear the warning.
    for (label, body) in [
        ("for-of target only", "let x; for (x of list) {}"),
        ("for-in target only", "let x; for (x in list) {}"),
        ("for-of declared target only", "for (const y of list) {}"),
    ] {
        assert_reports(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
    // A write to an import is a conflict, but 6133 still stands: the binding is
    // never read, so the only occurrence is not a use of it.
    assert_reports(
        "for-of target is not a read",
        "import { T } from './m';\nlet x; for (x of list) {}\n",
    );
}

/// A real read of a binding **inside** an object literal reads it.
///
/// This was the false positive that made the rule actively harmful: the old
/// token reader required "exactly one `{` deep and outside every `(…)`", so
/// *any* read that sat in a nested `{…}` or `(…)` within an object-literal
/// element was refused and the warning survived. On real `hapx new` code
/// (`hapx check --profile semantic`, and the LSP `internal_diagnostics`
/// projection) `let x = { a: g(UIAbility) }` flagged the live `UIAbility`
/// import.
///
///  fixed it structurally: a member value, a computed key and a
/// method body are ordinary expression nodes now — `PropertyAssignment`'s value
/// is a child node, `ComputedPropertyName` holds the key expression, and a
/// method's body is a real `BlockStatement` — so every identifier there is
/// classified like any other expression, and only a key, a member name or a
/// statement label is refused.
#[test]
fn a_read_inside_an_object_literal_element_reads_its_binding() {
    for (label, body) in [
        ("call in a value", "const o = { a: g(T) };"),
        ("nested object value", "const o = { a: { b: T } };"),
        ("parenthesised value", "const o = { a: (T) };"),
        ("call with two arguments", "const o = { a: f(T, 1) };"),
        ("method body", "const o = { m() { return T; } };"),
        ("getter body", "const o = { get a() { return T; } };"),
        (
            "async method body",
            "const o = { async m() { return T; } };",
        ),
        ("computed key call", "const o = { [f(T)]: 1 };"),
        ("computed key and value", "const o = { [f(T)]: T };"),
        ("array value", "const o = { a: [f(T)] };"),
        ("second element", "const o = { a: 1, b: g(T) };"),
        ("doubly nested object", "const o = { a: { b: { c: T } } };"),
        ("arkui bodyless child", "const o = { f(T) };"),
        // The ArkUI leading-dot tolerance element is the one object-literal
        // shape the parser leaves as bare tokens; its attribute arguments are
        // genuine reads, so the shared flat-run reader keeps them.
        (
            "arkui leading-dot attribute argument",
            "@Builder\nfunction f() { const o = { .width(T) }; }",
        ),
        (
            "arkui leading-dot argument beside an attribute",
            "@Builder\nfunction f() { const o = { .width(1).onDraw(T) }; }",
        ),
        ("shorthand in a nested object", "const o = { a: { T } };"),
        ("arrow body", "const o = { a: () => { return T; } };"),
        (
            "function expression body",
            "const o = { a: function() { return T; } };",
        ),
        (
            "return of a nested literal",
            "const o = { m() { return { a: T }; } };",
        ),
        (
            "switch case inside a body",
            "const o = { m() { switch (v) { case T: break; } } };",
        ),
        (
            "object literal inside a call",
            "const o = { a: f({ b: T }) };",
        ),
        (
            "object literal inside an array",
            "const o = { a: [{ b: T }] };",
        ),
        ("template in a value", "const o = { a: `${T}` };"),
        ("spread", "const o = { ...T, b: 1 };"),
        (
            "nested value beside a key",
            "const o = { a: { T: 1, b: T } };",
        ),
    ] {
        assert_clears(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
    // The negatives: the element-level key and method rules must survive, and a
    // *nested* key must still be a key at its own depth rather than reading.
    for (label, body) in [
        ("plain key", "const o = { T: 1 };"),
        ("second key", "const o = { a: 1, T: 2 };"),
        ("nested key", "const o = { a: { T: 1 } };"),
        ("doubly nested key", "const o = { a: { b: { T: 1 } } };"),
        ("key inside a computed key", "const o = { [{ T: 1 }]: 2 };"),
        (
            "key in a returned literal",
            "const o = { m() { return { T: 1 }; } };",
        ),
        ("method name", "const o = { T() { return 1; } };"),
        (
            "async method name",
            "const o = { async T() { return 1; } };",
        ),
        ("getter name", "const o = { get T() { return 1; } };"),
        ("setter name", "const o = { set T(v) { } };"),
        // The leading-dot run's attribute *name* is a member position, so a
        // same-named import is not read — the argument rule must not leak into
        // the name.
        (
            "arkui leading-dot attribute name",
            "@Builder\nfunction f() { const o = { .T(1) }; }",
        ),
        (
            "arkui leading-dot member argument",
            "@Builder\nfunction f() { const o = { .width(other.T) }; }",
        ),
        (
            "key in a local literal",
            "const o = { m() { const x = { T: 1 }; return x; } };",
        ),
        // A statement label declares the loop, it does not read a binding.
        (
            "label in a method body",
            "const o = { m() { T: for (;;) { break T; } } };",
        ),
        (
            "label in a child component",
            "const o = { m() { T: g(); } };",
        ),
    ] {
        assert_reports(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
    // A `switch` case label and a conditional's branches are not labels: the
    // guard keys on the statement start, which neither of them is.
    assert_clears(
        "conditional branches in a value",
        "import { T } from './m';\nconst o = { a: x ? T : y };\n",
    );
    assert_clears(
        "ternary in a call inside a value",
        "import { T } from './m';\nconst o = { a: g(x ? T : y) };\n",
    );
}

/// A large object literal is answered at scale.
///
/// This is a **performance** regression, not a wording one: the reader used to
/// rebuild the significant-token run and its nesting prefix for every
/// identifier token in the literal, which is quadratic in the element count.
/// Measured on an M-series laptop over a generated configuration literal
/// (`{ key0: value0, … }`), debug build:
///
/// ```text
/// properties    parse    bind    rule (before)    rule (after)
///        250      1 ms    0 ms          51 ms         0 ms
///        500      2 ms    0 ms         203 ms         1 ms
///       1000      4 ms    0 ms         820 ms         2 ms
/// ```
///
/// (release was 33 / 130 / 578 ms before, and 0 / 0 / 0 ms after.) The LSP
/// re-runs the rule on every keystroke of every open file, so a large generated
/// object literal was a real stall. The test pins the **behaviour** at scale
/// and prints the timings; it deliberately asserts no wall-clock bound, because
/// a timing assertion is flaky under load and would say more about the machine
/// than about the rule.
#[test]
fn a_large_object_literal_is_answered_at_scale() {
    for properties in [250usize, 500, 1000] {
        let literal = |last: &str| {
            let mut source = String::from("import { T } from './m';\nconst o = {\n  key0: value0");
            for index in 1..properties {
                source.push_str(&format!(",\n  key{index}: value{index}"));
            }
            source.push_str(&format!(",\n{last},\n}};\n"));
            source
        };
        // One dead binding with the read on the **last** element: every other
        // element is a value the reader must classify without mistaking it for
        // the read.
        let read = literal("  tail: T");
        let dead = literal("  tail: value");
        assert_clears(&format!("{properties} properties"), &read);
        assert_reports(&format!("{properties} properties, unread"), &dead);

        let parsed = parse_with_config(&dead, ParseConfig::default());
        let scope = bind_parsed(&parsed);
        let started = std::time::Instant::now();
        let reported = unused_import_diagnostics(&parsed.green, &scope);
        eprintln!(
            "{properties:>5} properties: parse+bind done, rule={}ms",
            started.elapsed().as_millis()
        );
        assert_eq!(
            reported.len(),
            1,
            "{properties} properties: one dead binding, one warning"
        );
    }
}

/// A property name inside an object literal is never a read, whatever role the
/// element gives it.
///
/// A `PropertyAssignment`'s key names the property rather than reading a
/// binding, and a member position (`other.T`) inside any member expression —
/// the value, a computed key, a nested literal or a call argument — names a
/// property of its qualifier. Both are refused, so a same-named import is not
/// cleared: the structured member nodes decide the key and the member, and the
/// one residual token run (the ArkUI leading-dot element) gets the shared
/// flat-run reader, whose member guard refuses the attribute name after `.`.
#[test]
fn an_object_literal_member_name_does_not_read_a_same_named_import() {
    for (label, body) in [
        ("value member", "const o = { a: other.T };"),
        ("computed key member", "const o = { [other.T]: 1 };"),
        (
            "computed key member, optional",
            "const o = { [other?.T]: 1 };",
        ),
        ("nested value member", "const o = { a: { b: other.T } };"),
        ("member in a call", "const o = { a: g(other.T) };"),
        ("member in an array", "const o = { a: [other.T] };"),
        (
            "arkui leading-dot attribute",
            "@Builder\nfunction f() { const o = { .width(100) }; }",
        ),
    ] {
        assert_reports(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
    // The qualifier of the same member is still a read, and a key that merely
    // *looks* qualified is still a key.
    assert_clears(
        "object literal member qualifier",
        "import { ns } from './m';\nconst o = { a: ns.T };\n",
    );
    assert_clears(
        "computed key member qualifier",
        "import { ns } from './m';\nconst o = { [ns.T]: 1 };\n",
    );
    assert_reports(
        "value member beside a used key",
        "import { T } from './m';\nconst o = { a: 1, b: other.T };\n",
    );
}

/// An enum member's initializer reads the binding.
///
/// Only the member's *name* declares; everything after the `=` is an ordinary
/// value expression, and the reader treated the whole flat run as declarations.
#[test]
fn an_enum_member_initializer_reads_its_binding() {
    for (label, body) in [
        ("single member", "enum E { A = T }"),
        ("second member", "enum E { A = 1, B = T }"),
        ("qualified initializer", "enum E { A = T.a }"),
    ] {
        assert_clears(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
    for (label, body) in [
        ("member name", "enum E { T }"),
        (
            "member name beside an initializer",
            "enum E { A = 1, T = 2 }",
        ),
        ("member position in an initializer", "enum E { A = o.T }"),
    ] {
        assert_reports(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
}

/// ArkTS's bodyless child component reads the binding.
///
/// This is the false positive that made the rule actively harmful: the parser
/// gives a component call **no** `EtsComponentExpression` node unless the child
/// has a trailing block, so `Foo({ T() })` reaches the object-literal reader as
/// a bare `{ T ( ) }` run — indistinguishable from a shorthand method by the
/// `name (` pair alone. The body's `{` after the `)` is the exact
/// disambiguator: `{ T() { … } }` declares a method, `{ T() }` is a call.
///
/// Driven through [`ParseConfig::arkts`] so this is the real DSL parse, not a
/// tolerant fallback.
#[test]
fn an_arkui_bodyless_child_component_reads_its_binding() {
    for (label, body) in [
        (
            "component child inside a call",
            "@Component struct X { build() { Foo({ T() }) } }",
        ),
        (
            "component child with a block",
            "@Component struct X { build() { Column() { T() { Text('a') } } } }",
        ),
        (
            "component child with attributes",
            "@Component struct X { build() { Column() { T('x').fontSize(12) } } }",
        ),
        (
            "root-level component",
            "@Component struct X { build() { T() { Text('a') } } }",
        ),
    ] {
        assert_clears(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
    // A real shorthand method still declares its name. `async` and `get` only
    // move the name one token later; the body brace after the `)` is what the
    // reader reads either way.
    for (label, body) in [
        ("shorthand method", "const o = { T() { return 1; } };"),
        (
            "async shorthand method",
            "const o = { async T() { return 1; } };",
        ),
        ("getter", "const o = { get T() { return 1; } };"),
        ("setter", "const o = { set T(v) { } };"),
    ] {
        assert_reports(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
}

/// ArkUI attribute arguments and decorator arguments are reads even though the
/// parser leaves them as tokens on their owning node.  Their names and object
/// keys remain non-reads: broadening the flat-run fallback must not let a
/// same-spelled property hide a dead import.
#[test]
fn arkui_attribute_and_decorator_arguments_read_without_reading_names() {
    for (label, body) in [
        (
            "attribute argument",
            "@Component struct X { build() { Column() { Text('a') }.width(T) } }",
        ),
        (
            "attribute callback body",
            "@Component struct X { build() { Column() { Text('a') }.onClick(() => { T(); }) } }",
        ),
        ("decorator argument", "@Extend(T) function f() {}"),
        ("decorator callee", "@T() function f() {}"),
    ] {
        assert_clears(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }

    for (label, body) in [
        (
            "attribute member name",
            "@Component struct X { build() { Column() { Text('a') }.T(10) } }",
        ),
        (
            "attribute argument object key",
            "@Component struct X { build() { Column() { Text('a') }.width({ T: 1 }) } }",
        ),
        ("decorator member name", "@decorators.T() function f() {}"),
        (
            "decorator argument object key",
            "@Extend({ T: 1 }) function f() {}",
        ),
    ] {
        assert_reports(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
}

// ------------------------------------------------------------------ purity

/// The rule is pure: the same snapshot answers the same way twice, and the
/// second query reaches the **provider** not at all.
///
/// The load-side count is the one that can fail. `snapshot.provider_reads()`
/// counts memo *misses*, which a memo guarantees to be zero on a repeat query —
/// asserting it is self-referential, so it is kept only as the weaker claim it
/// actually is. `MemLoaderIo::read_count` counts what reached the provider, so
/// it also sees a direct `LoaderIo` read that bypasses the snapshot, and a rule
/// that reached for the filesystem would show up in it. (The *first* `full`
/// query is not free — the resolution stage's own package scan and module
/// resolution read the provider, and did before this rule existed.)
#[test]
fn a_repeated_query_is_identical_and_free() {
    let fixture = Fixture::with_page(REPRO);
    let snapshot = fixture.snapshot();
    let file_id = snapshot.file_id(&uri(PAGE)).expect("interned");

    // Warm the snapshot first, then measure only what the second query costs.
    let first = check_diagnostics(&snapshot, file_id, CheckProfile::Full);
    assert!(
        unused_warnings(&first).len() == 1,
        "the fixture reaches the rule at all: {:?}",
        codes(&first)
    );
    fixture.io.clear_log();
    let misses_after_first = snapshot.provider_reads();

    let second = check_diagnostics(&snapshot, file_id, CheckProfile::Full);
    let reads_after_second = fixture.io.read_count();
    let misses_after_second = snapshot.provider_reads();

    assert_eq!(first, second, "the same snapshot answers the same way");
    assert_eq!(
        reads_after_second, 0,
        "the second query reached the provider {} time(s): no cache to fill, no state to grow",
        reads_after_second
    );
    assert_eq!(
        misses_after_second, misses_after_first,
        "the weaker claim this test also carries: the memo gained no miss"
    );

    // The rule itself, called twice over the same parse and scope: a pure
    // function of its two inputs, with no side effect to observe at all.
    let parsed = parse_with_config(REPRO, ParseConfig::default());
    let scope = bind_parsed(&parsed);
    fixture.io.clear_log();
    unused_import_diagnostics(&parsed.green, &scope);
    assert_eq!(
        fixture.io.read_count(),
        0,
        "the rule reaches no provider: it takes a CST and a scope and returns diagnostics"
    );
    // And it is deterministic across a fresh parse of the same text, not only
    // across two calls on one parse.
    let reparsed = parse_with_config(REPRO, ParseConfig::default());
    assert_eq!(
        unused_import_diagnostics(&parsed.green, &scope),
        unused_import_diagnostics(&reparsed.green, &bind_parsed(&reparsed))
    );
}

/// Nothing stale survives. The rule holds no state, so the warning follows the
/// *text*: an edit that reads the binding removes it in the same session, a
/// saved-and-closed file is still a check target with the same answer, and a
/// host rebuilt from the same inputs reaches the same conclusion.
#[test]
fn no_report_survives_a_document_close_or_a_snapshot_rebuild() {
    let io = fixture_disk(Some(REPRO));
    let mut host = host_with(project(), io.clone());
    host.open(document_for(PAGE, REPRO));
    assert_eq!(
        unused_warnings(&internal_diagnostics(&host.snapshot(), &uri(PAGE))).len(),
        1
    );

    // Save and close: the buffer is no longer an open document, so the LSP
    // pull has no target to publish for — but the file is still a check
    // target over its published input, and the rule answers the same way.
    host.save(&uri(PAGE));
    host.close(&uri(PAGE));
    let after_close = host.snapshot();
    let closed_id = after_close.file_id(&uri(PAGE)).expect("still interned");
    assert!(
        unused_warnings(&internal_diagnostics(&after_close, &uri(PAGE))).is_empty(),
        "a closed buffer is not an LSP diagnostic target"
    );
    assert_eq!(
        unused_warnings(&check_diagnostics(
            &after_close,
            closed_id,
            CheckProfile::Full
        ))
        .len(),
        1,
        "the published input is still checked, with the rule recomputed"
    );

    // A rebuilt host over the same disk sees exactly the same thing: the
    // warning is a function of the file, never of the session that saw it.
    let mut rebuilt = host_with(project(), io);
    rebuilt.preload_project();
    let rebuilt_id = rebuilt
        .snapshot()
        .file_id(&uri(PAGE))
        .expect("interned by the preload");
    assert_eq!(
        unused_warnings(&check_diagnostics(
            &rebuilt.snapshot(),
            rebuilt_id,
            CheckProfile::Full
        ))
        .len(),
        1,
        "a rebuilt host over the same inputs answers the same way"
    );

    // And an edit that uses the binding removes the warning immediately, so
    // nothing cached survives the change either.
    let fixed = REPRO.replace(
        "    return want",
        "    let ability = UIAbility;\n    return want",
    );
    host.open(document_for(PAGE, &fixed));
    assert!(
        unused_warnings(&internal_diagnostics(&host.snapshot(), &uri(PAGE))).is_empty(),
        "the warning leaves as soon as the binding is read"
    );
}

/// The shared classifier's **undecidable** state keeps the warning (issue
///
/// `unused_imports` reads exactly [`SyntaxRole::Reference`] from
/// `analysis::syntax_role`: a position the classifier cannot decide is not a
/// use, and the conservative direction is the warning. These are the shapes the
/// classifier answers `Undecidable` for — a label declaration and its
/// reference, and the alias side of an export clause — and each must leave the
/// import reported, while the shapes beside them that *do* read the same
/// spelling clear it.
#[test]
fn an_undecidable_position_never_clears_the_warning() {
    for (label, body) in [
        ("label reference", "T: while (true) { break T; }"),
        ("continue reference", "T: while (true) { continue T; }"),
        ("label declaration", "T: while (true) { break; }"),
        (
            "export alias side",
            "const local = 1;\nexport { local as T };",
        ),
    ] {
        assert_reports(label, &format!("import {{ T }} from './m';\n{body}\n"));
    }
    // The reads beside those shapes do clear it: a label's own `while`
    // condition and an export clause's local name.
    assert_clears(
        "a label is not its loop's condition",
        "import { T } from './m';\nT: while (T) { break T; }\n",
    );
    assert_clears(
        "an export clause's local name reads",
        "import { T } from './m';\nexport { T as alias };\n",
    );
}

// --------------------------- local re-exports

/// The sibling module the issue's repro imports from. It exists on the
/// in-memory "disk" under the page's own directory, so `./model` is a real
/// resolution target: the pipeline assertions below cannot pass by accident on
/// a `4002`-only answer.
const MODEL: &str = "/unused-import/project/entry/src/main/ets/pages/model.ets";
const MODEL_TEXT: &str = concat!(
    "export interface User {\n",
    "  name: string;\n",
    "}\n",
    "export interface Role {\n",
    "  name: string;\n",
    "}\n",
    "export const x: number = 1;\n",
);

/// A page that imports from `./model`, with the module published beside it.
fn model_fixture(source: &str) -> Fixture {
    let io = fixture_disk(Some(source));
    io.add_file(MODEL, MODEL_TEXT.to_string());
    Fixture::with_page_in(io, source)
}

/// a **local re-export** reads the local binding it names, in
/// either export form and in either import space.
///
/// The repro (`import type { User, Role as UserRole } …; export type { User,
/// UserRole };`) is exactly the shape TypeScript's own `noUnusedLocals`
/// accepts: the export clause's specifiers are references to the local
/// bindings, so the bindings are read. The rule already classifies them as
/// references (`analysis::syntax_role`), and the defect was that the claim's
/// namespace filter then dropped them: `export type { … }` is a *clause
/// modifier*, not type-annotation syntax, so the shared `NamespaceIndex`
/// places a specifier in value space while a `type`-modified import binds type
/// space only. The `Role as UserRole` alias half is the same judgement.
///
/// The fix is deliberately not "type-only clauses are special": a local
/// re-export publishes whatever meaning the local name has, so `export { A }`
/// of a type-only binding and `export type { A }` of a value binding are uses
/// too. All four rows below are asserted.
#[test]
fn a_local_reexport_reads_the_binding_it_names() {
    for (label, source) in [
        (
            "type re-export of type-only bindings, alias included",
            "import type { User, Role as UserRole } from './model';\n\
             export type { User, UserRole };\n",
        ),
        (
            "value re-export of a type-only binding",
            "import type { User } from './model';\nexport { User };\n",
        ),
        (
            "type re-export of a value binding",
            "import { User } from './model';\nexport type { User };\n",
        ),
        (
            "value re-export of an aliased value binding",
            "import { Role as UserRole } from './model';\nexport { UserRole };\n",
        ),
    ] {
        assert_clears(label, source);
    }
}

/// the star forms bind nothing and name no local binding, so they
/// cannot contribute a 6133 — and, for the same reason, cannot clear one.
#[test]
fn star_reexports_neither_report_nor_clear() {
    for (label, source) in [
        ("value star", "export * from './model';\n"),
        ("type star", "export type * from './model';\n"),
        (
            "both stars",
            "export * from './model';\nexport type * from './model';\n",
        ),
    ] {
        assert_eq!(
            rule(source),
            Vec::new(),
            "{label}: a star re-export binds nothing, so it has nothing to report: {:?}",
            show(source)
        );
    }
    // A star re-export names *another module's* declarations; it does not read
    // a same-named local binding, so the dead import still reports.
    assert_reports_binding(
        "x",
        "a star re-export is not a local read",
        "import { x } from './model';\nexport * from './model';\n",
    );
}

///  boundary: re-exporting one name does not clear its sibling that
/// is not re-exported.
#[test]
fn only_the_reexported_sibling_is_cleared() {
    let source = "import type { User, Role } from './model';\nexport type { User };\n";
    let reported = reported(source);
    assert_eq!(
        reported,
        vec![(span_of(source, "Role", 0), "Role".to_string())],
        "the unreexported sibling is still dead: {:?}",
        show(source)
    );
}

///  non-regression half: the fix must not silence genuinely
/// unused imports. A type-only binding with no re-export and an unused value
/// binding both keep their 6133, on their own tokens.
#[test]
fn genuinely_unused_imports_still_report() {
    for (label, source, anchor) in [
        (
            "type-only import with no re-export",
            "import type { User } from './model';\n",
            "User",
        ),
        (
            "value import with no read",
            "import { x } from './model';\n",
            "x",
        ),
    ] {
        let reported = reported(source);
        assert_eq!(
            reported,
            vec![(span_of(source, anchor, 0), anchor.to_string())],
            "{label}: the warning must stand: {:?}",
            show(source)
        );
    }
}

///  through the real pipeline, with `./model` resolvable: the LSP
/// projection and both check profiles that run the declaration stage report
/// **no** 6133 for every positive shape, and the resolution stage reports no
/// `4001`/`4002` for the specifier (so no shape passes for environment reasons).
#[test]
fn the_reexport_shapes_are_silent_through_every_pipeline_entry() {
    for (label, source) in [
        (
            "type re-export of type-only bindings, alias included",
            "import type { User, Role as UserRole } from './model';\n\
             export type { User, UserRole };\n",
        ),
        (
            "value re-export of a type-only binding",
            "import type { User } from './model';\nexport { User };\n",
        ),
        (
            "type re-export of a value binding",
            "import { User } from './model';\nexport type { User };\n",
        ),
        (
            "value re-export of an aliased value binding",
            "import { Role as UserRole } from './model';\nexport { UserRole };\n",
        ),
    ] {
        let fixture = model_fixture(source);
        let snapshot = fixture.snapshot();
        let file_id = snapshot.file_id(&uri(PAGE)).expect("interned");
        let lsp = internal_diagnostics(&snapshot, &uri(PAGE));
        let semantic = check_diagnostics(&snapshot, file_id, CheckProfile::Semantic);
        let full = check_diagnostics(&snapshot, file_id, CheckProfile::Full);
        for (entry, diagnostics) in [
            ("LSP pull diagnostics", &lsp),
            ("hapx check --profile semantic", &semantic),
            ("hapx check --profile full", &full),
        ] {
            assert_eq!(
                warning_shapes(diagnostics),
                Vec::new(),
                "{label} / {entry}: a local re-export is a use: {:?}",
                show(source)
            );
            assert!(
                !diagnostics
                    .iter()
                    .any(|diagnostic| matches!(diagnostic.code.number(), 4001 | 4002)),
                "{label} / {entry}: ./model must resolve, so the fixture is not an \
                 environment-only pass: {:?}",
                diagnostics
                    .iter()
                    .map(|diagnostic| (diagnostic.code.number(), diagnostic.message.clone()))
                    .collect::<Vec<_>>()
            );
        }
    }
}

///  non-regression half through the same three entries: the
/// genuinely unused import keeps its one 6133 on the binding token, and the
/// boundary fixture reports only the sibling that is not re-exported.
#[test]
fn the_unused_import_negatives_hold_through_every_pipeline_entry() {
    for (label, source, anchor) in [
        (
            "type-only import with no re-export",
            "import type { User } from './model';\n",
            "User",
        ),
        (
            "value import with no read",
            "import { x } from './model';\n",
            "x",
        ),
        (
            "only the re-exported sibling clears",
            "import type { User, Role } from './model';\nexport type { User };\n",
            "Role",
        ),
    ] {
        let expected = span_of(source, anchor, 0);
        let fixture = model_fixture(source);
        let snapshot = fixture.snapshot();
        let file_id = snapshot.file_id(&uri(PAGE)).expect("interned");
        for (entry, diagnostics) in [
            (
                "LSP pull diagnostics",
                internal_diagnostics(&snapshot, &uri(PAGE)),
            ),
            (
                "hapx check --profile semantic",
                check_diagnostics(&snapshot, file_id, CheckProfile::Semantic),
            ),
            (
                "hapx check --profile full",
                check_diagnostics(&snapshot, file_id, CheckProfile::Full),
            ),
        ] {
            assert_eq!(
                warning_shapes(&diagnostics),
                vec![(6133, Severity::Warning, expected)],
                "{label} / {entry}: exactly the dead binding reports: {:?}",
                show(source)
            );
        }
    }
}
