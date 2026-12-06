//! The result type of an **ambient (`declare`) function declaration** survives
//! its optional trailing semicolon.
//!
//! # The defect these pins guard
//!
//! `@ohos/hypium` 1.0.25 ships `export declare function expect(actualValue?:
//! allExpectType): Assert` **without** a trailing semicolon (its `index.ets`
//! line 93, and the same shape at `index.d.ts` line 97). The declaration itself
//! is modelled — `expect`'s own definition and hover answer, and `const value =
//! expect(1)` hover reports `type: Assert` — but every member read off that
//! result (`value.assertEqual(1)`, `expect(shop.name).assertEqual(…)`) answered
//! nothing.
//!
//! The parser already ends a bodyless function declaration at `;`, `}`,
//! end-of-file or the line break before the next declaration (`parse_function`'s
//! `parseFunctionBlockOrSemicolon` arm), so the result annotation `Assert` is
//! inside the declaration either way. The read side disagreed: the annotation
//! region readers only accepted a written **declaration boundary** token after
//! the chain, and neither end-of-file nor the declaration-ending line break is
//! one of them, so the whole annotation read as *unreadable* and the result type
//! body was lost.
//!
//! # What is pinned
//!
//! * a hermetic `@ohos/hypium` dependency whose `expect` declaration has **no**
//!   trailing semicolon answers the same `Assert.assertEqual` declaration as the
//!   semicolon form — through a local that carries the call and through the
//!   chained call;
//! * the boundary shapes: the next token is another declaration, the
//!   declaration is the file's last one, an interface member declaration without
//!   its semicolon, an overload group written without them, and a `declare`-only
//!   (no `export`) modifier run;
//! * failure and cleanup: the members are answered only while the dependency
//!   text declares them — the semicolon form answers the same target, and a
//!   surface that removes the member or the declaration leaves no stale answer.

use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::hover::hover;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::{offset_of_any, position_at, position_of};
use arkts_lsp_test_support::sdk_fixture::SdkFixture;
use arkts_lsp_test_support::snapshot::single_module_project;
use lsp_types::{Location, Range};

/// The project-relative path of the dependency's declaration surface: the real
/// package ships `index.ets` beside `index.d.ts`, and the package entry ladder
/// picks `index.ets` first, so that is the file the server analyses.
const HYPIUM_REL: &str = "oh_modules/@ohos/hypium/index.ets";
/// The dependency's own manifest, in the shipped shape: a runtime `main`, no
/// `types`, so the package entry is the index ladder's first existing candidate.
const HYPIUM_PACKAGE: &str = "{ name: '@ohos/hypium', version: '1.0.25', main: 'index.js' }\n";
/// The project manifest that installs the test dependency.
const OH_PACKAGE: &str = "{ name: '@app/entry', devDependencies: { '@ohos/hypium': '1.0.25' } }\n";
/// A project **test** source: the root the issue's evidence lives in.
const TEST_REL: &str = "entry/src/test/ShopModelData.test.ets";

/// The issue's reproduction: `expect` is a declared function whose result is
/// `Assert`, written **without** a trailing semicolon and followed by another
/// declaration. `Assert`'s members are the shipped shape too — semicolon-less
/// member signatures inside the interface, followed by another member.
const HYPIUM_NO_SEMICOLON: &str = "\
export declare type allExpectType = number | string | boolean;

export declare interface Assert {
  assertEqual(expected: allExpectType): void
  message(msg: string): Assert
  assertUndefined(): void;
}

export declare function expect(actualValue?: allExpectType): Assert

export declare function describe(desc: string, func: Function): void;
";

/// [`HYPIUM_NO_SEMICOLON`] with the terminators the issue names as the control:
/// the result annotation and the member signatures end with `;`.
const HYPIUM_WITH_SEMICOLON: &str = "\
export declare type allExpectType = number | string | boolean;

export declare interface Assert {
  assertEqual(expected: allExpectType): void;
  message(msg: string): Assert;
  assertUndefined(): void;
}

export declare function expect(actualValue?: allExpectType): Assert;

export declare function describe(desc: string, func: Function): void;
";

/// A semicolon-less **overload group**: both signatures declare `make`.
const HYPIUM_OVERLOAD_NO_SEMICOLON: &str = "\
export declare interface Box {
  value(): number;
}

export declare function make(seed: number): Box
export declare function make(seed: string): Box

export declare function consume(box: Box): void;
";

// ---------------------------------------------------------------- the fixture

struct Fixture {
    open_uri: String,
    fixture: SdkFixture,
    snapshot: AnalysisSnapshot,
}

/// A hermetic host over `source` at the project test root, with `declaration`
/// installed as the dependency's surface and every other file present but
/// closed.
fn fixture(declaration: &str, source: &str) -> Fixture {
    let fixture = SdkFixture::new()
        .project_file("oh-package.json5", OH_PACKAGE)
        .project_file("oh_modules/@ohos/hypium/oh-package.json5", HYPIUM_PACKAGE)
        .project_file(HYPIUM_REL, declaration)
        .project_file(TEST_REL, source);
    let io: Arc<MemLoaderIo> = fixture.mem_io();
    let source_root = fixture.project_path("entry/src/main/ets");
    let project = single_module_project(
        fixture.project_root(),
        &source_root,
        &[],
        SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        "declare-result-semicolon",
    );
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        fixture.sdk_root().to_path_buf(),
    ));
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the fixture preload reports no failure: {:?}",
        load.report.failures
    );
    let path = fixture.project_path(TEST_REL);
    let open_uri = path_to_uri(&path);
    host.open_document(Document::from_path(open_uri.clone(), &path, 1, source));
    let snapshot = host.snapshot();
    Fixture {
        open_uri,
        fixture,
        snapshot,
    }
}

impl Fixture {
    fn definitions_at(&self, source: &str, needle: &str, occurrence: usize) -> Vec<Location> {
        definitions(
            &self.snapshot,
            &self.open_uri,
            position_of(source, needle, occurrence),
        )
    }

    /// The single definition target of `needle#occurrence`.
    fn target(&self, source: &str, needle: &str, occurrence: usize) -> Location {
        let mut found = self.definitions_at(source, needle, occurrence);
        assert_eq!(
            found.len(),
            1,
            "`{needle}` #{occurrence} answers exactly one declaration: {found:?}"
        );
        found.pop().expect("one target")
    }

    fn hover_markdown(&self, source: &str, needle: &str, occurrence: usize) -> Option<String> {
        hover(
            &self.snapshot,
            &self.open_uri,
            position_of(source, needle, occurrence),
        )
        .map(|contents| match contents.contents {
            lsp_types::HoverContents::Markup(markup) => markup.value,
            other => panic!("hover is markdown, got {other:?}"),
        })
    }

    /// The dependency URI plus the range of `name` inside the `inside`
    /// declaration text the fixture wrote.
    fn declaration(&self, source: &str, inside: &str, name: &str) -> Location {
        Location {
            uri: path_to_uri(&self.fixture.project_path(HYPIUM_REL))
                .parse()
                .expect("a valid declaration URI"),
            range: name_in(source, inside, name),
        }
    }

    /// Whether the round trip answers nothing at all.
    fn answers_nothing(&self, source: &str, needle: &str, occurrence: usize) -> bool {
        self.definitions_at(source, needle, occurrence).is_empty()
            && self.hover_markdown(source, needle, occurrence).is_none()
    }
}

/// The range of `name` inside the first `declaration` of `source`.
fn name_in(source: &str, declaration: &str, name: &str) -> Range {
    let base = offset_of_any(source, declaration, 0);
    let at = base
        + source[base..]
            .find(name)
            .unwrap_or_else(|| panic!("{name:?} is part of the declaration {declaration:?}"));
    Range::new(
        position_at(source, at),
        position_at(source, at + name.len()),
    )
}

/// The page the issue reproduces with, through a local that carries the call.
const PAGE_WITH_LOCAL: &str = "\
import { expect } from '@ohos/hypium';

const value = expect(1);
value.assertEqual(1);
";

/// The chained spelling of the issue's real case.
const PAGE_CHAINED: &str = "\
import { expect } from '@ohos/hypium';

const shop = { name: 'x' };
expect(shop.name).assertEqual('x');
";

// ---------------------------------------------------------------- the defect

/// The issue's reproduction: `const value = expect(1)` then `value.assertEqual`.
#[test]
fn a_semicolon_less_result_type_answers_its_member() {
    let fixture = fixture(HYPIUM_NO_SEMICOLON, PAGE_WITH_LOCAL);
    assert_eq!(
        fixture.target(PAGE_WITH_LOCAL, "assertEqual", 0),
        fixture.declaration(HYPIUM_NO_SEMICOLON, "assertEqual(expected", "assertEqual"),
        "the member read off the call's result answers `Assert.assertEqual`"
    );
    assert!(
        fixture
            .hover_markdown(PAGE_WITH_LOCAL, "assertEqual", 0)
            .is_some_and(|markdown| markdown.contains("assertEqual")),
        "hover describes the same member"
    );
}

/// The chained spelling the issue's real case uses: no local in between.
#[test]
fn a_semicolon_less_result_type_answers_a_chained_member() {
    let fixture = fixture(HYPIUM_NO_SEMICOLON, PAGE_CHAINED);
    assert_eq!(
        fixture.target(PAGE_CHAINED, "assertEqual", 0),
        fixture.declaration(HYPIUM_NO_SEMICOLON, "assertEqual(expected", "assertEqual"),
        "the chain's last member answers `Assert.assertEqual`"
    );
}

/// The control the issue names: the same surface **with** the semicolons. The
/// two texts answer the same declaration.
#[test]
fn the_semicolon_form_answers_the_same_declaration() {
    let without = fixture(HYPIUM_NO_SEMICOLON, PAGE_WITH_LOCAL);
    let with = fixture(HYPIUM_WITH_SEMICOLON, PAGE_WITH_LOCAL);
    let expected = with.declaration(HYPIUM_WITH_SEMICOLON, "assertEqual(expected", "assertEqual");
    assert_eq!(
        with.target(PAGE_WITH_LOCAL, "assertEqual", 0),
        expected,
        "the semicolon form answers `Assert.assertEqual`"
    );
    assert_eq!(
        without.target(PAGE_WITH_LOCAL, "assertEqual", 0),
        expected,
        "the semicolon-less form answers the same declaration"
    );
}

/// A semicolon-less **overload group** still answers its result body.
#[test]
fn a_semicolon_less_overload_group_keeps_its_result_type() {
    let source = "\
import { make } from '@ohos/hypium';

const box = make(1);
box.value();
";
    let fixture = fixture(HYPIUM_OVERLOAD_NO_SEMICOLON, source);
    assert_eq!(
        fixture.target(source, "value", 0),
        fixture.declaration(HYPIUM_OVERLOAD_NO_SEMICOLON, "value(): number", "value"),
        "the overload group's result type answers `Box.value`"
    );
}

/// A `declare`-only (no `export`) function declaration at **end of file**, with
/// semicolon-less interface members beside it: the ambient shapes the issue's
/// boundary list names, read in the file that declares them.
#[test]
fn a_local_declare_function_at_end_of_file_keeps_its_result_type() {
    let source = "\
declare interface Assert {
  assertEqual(expected: number): void
  message(msg: string): Assert
  assertUndefined(): void;
}

declare function expect(actualValue?: number): Assert

const value = expect(1);
value.assertEqual(1);
";
    let fixture = fixture(HYPIUM_NO_SEMICOLON, source);
    assert_eq!(
        fixture.target(source, "assertEqual", 0),
        Location {
            uri: fixture.open_uri.parse().expect("a valid document URI"),
            range: name_in(source, "assertEqual(expected", "assertEqual"),
        },
        "the file-local declaration's result type answers its member"
    );
}

// -------------------------------------------------------- failure and cleanup

/// A dependency that no longer declares the member leaves no stale answer.
#[test]
fn a_dependency_that_no_longer_declares_the_member_answers_nothing() {
    let without_member = "\
export declare type allExpectType = number | string | boolean;

export declare interface Assert {
  assertIdentical(expected: allExpectType): void;
}

export declare function expect(actualValue?: allExpectType): Assert
";
    let fixture = fixture(without_member, PAGE_CHAINED);
    assert!(
        fixture.answers_nothing(PAGE_CHAINED, "assertEqual", 0),
        "a member the declaration does not carry answers nothing"
    );
}

/// A dependency that no longer declares the function leaves no stale answer.
#[test]
fn a_dependency_that_no_longer_declares_the_function_answers_nothing() {
    let without_declaration = "\
export declare type allExpectType = number | string | boolean;

export declare interface Assert {
  assertEqual(expected: allExpectType): void;
}
";
    let fixture = fixture(without_declaration, PAGE_CHAINED);
    assert!(
        fixture.answers_nothing(PAGE_CHAINED, "assertEqual", 0),
        "a member reached through a declaration the surface does not carry answers nothing"
    );
}
