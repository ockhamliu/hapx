//! Query-level coverage for the `sys.*` and `$rawfile` identity families
//!
//! Every input is a frozen, in-memory [`ResourceInputs`]: the queries read no
//! files and start no processes (`R1-NO-QUERY-IO`), so a rebuild over fresh
//! inputs is the whole story a watcher/reload can deliver — test 9 uses exactly
//! that to prove stale inputs are cleared, not carried. The fail-closed claims
//! here are the ones the contract forbids faking: a missing SDK never
//! mass-reports system resources absent; a truncated or unpublished rawfile
//! listing never claims a file absent; rawfile existence is **case-exact**
//! shadowed and dynamic calls answer nothing; and out-of-bounds paths are a
//! fact about the spelling, never a filesystem probe.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::resources::{
    CallFamily, RCall, RawfileRefParse, ResourceDependencies, ResourceIndex, ResourceInputs,
    ResourceLimits, ResourceRoot, ResourceScope, ResourceVisibility, SysProvenance,
    SysResourceDecl, SysResourceId, SysResourceInputs, SysResourceKind, SysResourceRefParse,
    build_index, call_family, parse_rawfile_reference, parse_sys_reference, r_calls_in,
    r_completion, r_diagnostics, r_hover, rawfile_completion, rawfile_definition,
    rawfile_diagnostics, rawfile_hover, rawfile_resolve, sys_definition, sys_diagnostics,
    sys_hover,
};
use arkts_lsp::syntax::parse;
use arkts_lsp::text::{TextPosition, TextRange};

const ENTRY_ROOT: &str = "/p/entry/src/main/resources";
const FEATURE_ROOT: &str = "/p/feature/src/main/resources";

fn calls(source: &str) -> Vec<RCall> {
    r_calls_in(&parse(source).green, TextPosition::new(0))
}

fn caret_after(source: &str, needle: &str) -> TextPosition {
    TextPosition::new((source.find(needle).expect("needle") + needle.len()) as u32)
}

fn entry_root() -> ResourceRoot {
    ResourceRoot {
        dir: PathBuf::from(ENTRY_ROOT),
        scope: ResourceScope::Module("entry".to_string()),
    }
}

fn feature_root() -> ResourceRoot {
    ResourceRoot {
        dir: PathBuf::from(FEATURE_ROOT),
        scope: ResourceScope::Module("feature".to_string()),
    }
}

/// A frozen input surface: `files` are `(path, text)` pairs under the roots.
fn inputs(
    roots: &[ResourceRoot],
    files: &[&str],
    sys: Option<SysResourceInputs>,
) -> ResourceInputs {
    ResourceInputs {
        roots: roots.to_vec(),
        files: files
            .iter()
            .map(|path| (PathBuf::from(path), Arc::<str>::from("")))
            .collect(),
        directories: BTreeSet::from([PathBuf::from(ENTRY_ROOT), PathBuf::from("base/element")]),
        degraded: Vec::new(),
        sys,
    }
}

fn vis<'a>(index: &'a ResourceIndex, module: Option<&str>) -> ResourceVisibility<'a> {
    ResourceVisibility::new(
        index,
        &ResourceDependencies::default(),
        module,
        &ResourceLimits::default(),
    )
}

fn decl(kind: SysResourceKind, name: &str, value: Option<&str>) -> SysResourceDecl {
    SysResourceDecl {
        id: SysResourceId::new(kind, name),
        file: Some(PathBuf::from("/sdk/tables/color_table.json")),
        name_range: TextRange::empty(TextPosition::new(7)),
        value: value.map(str::to_string),
        provenance: SysProvenance {
            sdk: "HarmonyOS-SDK".to_string(),
            api: Some(12),
        },
    }
}

fn sys_table(declarations: Vec<SysResourceDecl>) -> SysResourceInputs {
    SysResourceInputs {
        provenance: SysProvenance {
            sdk: "HarmonyOS-SDK".to_string(),
            api: Some(12),
        },
        declarations,
        degraded: Vec::new(),
    }
}

#[test]
fn case_exact_rawfile_existence_reports_the_wrong_case_only() {
    // The comment-11741 scenario: `rawfile/avatar.PNG` exists, a reference
    // spells `avatar.png`, and `base/media/avatar.png` is a **different
    // resource kind** that must not silence (or satisfy) the rawfile claim.
    let index = build_index(
        &inputs(
            &[entry_root()],
            &[
                "/p/entry/src/main/resources/base/media/avatar.png",
                "/p/entry/src/main/resources/rawfile/avatar.PNG",
            ],
            None,
        ),
        &ResourceLimits::default(),
    );
    let rawfile = index.rawfile();
    assert!(rawfile.completeness().is_complete());
    assert!(
        rawfile.resolve("avatar.PNG").is_some(),
        "the published casing resolves"
    );
    assert!(
        rawfile.resolve("avatar.png").is_none(),
        "existence is case-exact: a media file of the same name is not a rawfile, and a different-cased file is not this one"
    );

    let source = "const x = $rawfile('avatar.png');";
    let found = calls(source);
    let visibility = vis(&index, Some("entry"));
    let diagnostics = rawfile_diagnostics(&visibility, &found, &ResourceLimits::default());
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code, "rawfile-missing");
    assert!(
        diagnostics[0].message.contains("avatar.png"),
        "the message names the spelled path: {}",
        diagnostics[0].message
    );
    assert_eq!(
        diagnostics[0].range, found[0].argument_range,
        "the diagnostic covers the reference literal exactly"
    );

    // The negative case: the case matches and nothing is reported.
    let source = "const x = $rawfile('avatar.PNG');";
    let found = calls(source);
    assert!(rawfile_diagnostics(&visibility, &found, &ResourceLimits::default()).is_empty());
    let lookup = rawfile_resolve(&visibility, &found, caret_after(source, "avatar.PNG"));
    assert!(
        lookup.expect("lookup").entry.is_some(),
        "the right case resolves"
    );

    // Hover over the wrong case says "no such rawfile" — the same claim the
    // diagnostic makes, never a contradiction.
    let source = "const x = $rawfile('avatar.png');";
    let found = calls(source);
    let hover =
        rawfile_hover(&visibility, &found, caret_after(source, "avatar.png")).expect("hover");
    assert!(
        hover.markdown.contains("no such rawfile"),
        "{}",
        hover.markdown
    );
}

#[test]
fn an_unpublished_rawfile_directory_suppresses_missing_diagnostics() {
    let index = build_index(
        &inputs(
            &[entry_root()],
            &["/p/entry/src/main/resources/base/element/string.json"],
            None,
        ),
        &ResourceLimits::default(),
    );
    let source = "const x = $rawfile('anything');";
    let found = calls(source);
    let visibility = vis(&index, Some("entry"));
    assert!(
        rawfile_diagnostics(&visibility, &found, &ResourceLimits::default()).is_empty(),
        "a never-published rawfile directory is unknown, not evidence of absence"
    );
    let hover = rawfile_hover(&visibility, &found, caret_after(source, "anything")).expect("hover");
    assert!(
        hover
            .degraded
            .iter()
            .any(|r| r.contains("rawfile surface: missing")),
        "{:?}",
        hover.degraded
    );
}

#[test]
fn a_missing_sdk_never_reports_every_system_resource_absent() {
    let index = build_index(
        &inputs(&[entry_root()], &[], None),
        &ResourceLimits::default(),
    );
    assert!(!index.sys().completeness().is_complete());
    let source = "const x = $r('sys.color.some_ohos_name');";
    let found = calls(source);
    let visibility = vis(&index, Some("entry"));
    assert!(
        sys_diagnostics(&visibility, &found, &ResourceLimits::default()).is_empty(),
        "an unpublished SDK surface must not turn every sys reference into a missing resource"
    );
    let hover = sys_hover(&visibility, &found, caret_after(source, "some_ohos_name"))
        .expect("a sys reference still hovers its own spelling");
    assert!(hover.markdown.contains("sys.color.some_ohos_name"));
    assert!(
        !hover.degraded.is_empty(),
        "the degradation is observable, never silent"
    );
    assert!(sys_definition(&visibility, &found, caret_after(source, "name")).is_empty());
}

#[test]
fn a_complete_sdk_table_reports_absent_and_carries_provenance() {
    let index = build_index(
        &inputs(
            &[entry_root()],
            &[],
            Some(sys_table(vec![decl(
                SysResourceKind::Color,
                "present",
                Some("#FFFFFF"),
            )])),
        ),
        &ResourceLimits::default(),
    );
    let visibility = vis(&index, Some("entry"));

    let source = "const x = $r('sys.color.present');";
    let found = calls(source);
    let offset = caret_after(source, "present");
    assert!(sys_diagnostics(&visibility, &found, &ResourceLimits::default()).is_empty());
    let hover = sys_hover(&visibility, &found, offset).expect("hover");
    assert!(hover.markdown.contains("provided by"), "{}", hover.markdown);
    assert!(hover.markdown.contains("HarmonyOS-SDK (API 12)"));
    assert!(hover.markdown.contains("#FFFFFF"));
    assert_eq!(hover.range, found[0].argument_range);
    let locations = sys_definition(&visibility, &found, offset);
    assert_eq!(locations.len(), 1);
    assert_eq!(
        locations[0].file,
        PathBuf::from("/sdk/tables/color_table.json")
    );
    assert_eq!(locations[0].range, TextRange::empty(TextPosition::new(7)));

    let source = "const x = $r('sys.color.absent');";
    let found = calls(source);
    let diagnostics = sys_diagnostics(&visibility, &found, &ResourceLimits::default());
    assert_eq!(
        diagnostics.len(),
        1,
        "a **complete** table may claim absence"
    );
    assert_eq!(diagnostics[0].code, "resource-missing");
    assert!(diagnostics[0].message.contains("sys.color.absent"));
}

#[test]
fn a_partial_sdk_table_never_claims_absent() {
    let mut inputs = inputs(
        &[entry_root()],
        &[],
        Some(sys_table(vec![decl(
            SysResourceKind::Color,
            "present",
            None,
        )])),
    );
    inputs.sys.as_mut().expect("sys").degraded = vec!["unreadable section".to_string()];
    let index = build_index(&inputs, &ResourceLimits::default());
    assert!(!index.sys().completeness().is_complete());
    let source = "const x = $r('sys.color.absent');";
    let found = calls(source);
    let visibility = vis(&index, Some("entry"));
    assert!(
        sys_diagnostics(&visibility, &found, &ResourceLimits::default()).is_empty(),
        "a truncated SDK table is not evidence of absence"
    );
    let hover = sys_hover(&visibility, &found, caret_after(source, "absent")).expect("hover");
    assert!(
        hover
            .degraded
            .iter()
            .any(|reason| reason.contains("system-resource surface: partial")),
        "{:?}",
        hover.degraded
    );
}

#[test]
fn sys_and_app_identities_stay_separate() {
    // The app declares `app.color.avatar`; the (complete) SDK table does not
    // declare `sys.color.avatar`. Neither identity may satisfy the other.
    let mut base = inputs(&[entry_root()], &[], Some(sys_table(Vec::new())));
    base.files.insert(
        PathBuf::from("/p/entry/src/main/resources/base/element/color.json"),
        Arc::<str>::from("{ \"color\": [ { \"name\": \"avatar\", \"value\": \"\" } ] }"),
    );
    let index = build_index(&base, &ResourceLimits::default());
    let visibility = vis(&index, Some("entry"));

    let sys_source = "const x = $r('sys.color.avatar');";
    let sys_calls = calls(sys_source);
    let sys_offset = caret_after(sys_source, "avatar");
    assert_eq!(
        call_family(&sys_calls, sys_offset),
        Some(CallFamily::Sys),
        "a sys spelling dispatches to the system family"
    );
    assert!(
        r_diagnostics(&visibility, &sys_calls, &ResourceLimits::default()).is_empty(),
        "an app query never claims a sys reference missing"
    );
    assert!(r_hover(&visibility, &sys_calls, sys_offset).is_none());
    assert_eq!(
        sys_diagnostics(&visibility, &sys_calls, &ResourceLimits::default()).len(),
        1,
        "the app declaration does not satisfy the sys identity"
    );

    let app_source = "const x = $r('app.color.avatar');";
    let app_calls = calls(app_source);
    let app_offset = caret_after(app_source, "avatar");
    assert_eq!(
        call_family(&app_calls, app_offset),
        Some(CallFamily::App),
        "an app spelling dispatches to the app family"
    );
    assert!(r_diagnostics(&visibility, &app_calls, &ResourceLimits::default()).is_empty());
    assert!(sys_diagnostics(&visibility, &app_calls, &ResourceLimits::default()).is_empty());

    // `$rawfile` is a third family: its call never reaches either `$r` query.
    let raw_source = "const x = $rawfile('avatar.PNG');";
    let raw_calls = calls(raw_source);
    assert_eq!(
        call_family(&raw_calls, caret_after(raw_source, "avatar.PNG")),
        Some(CallFamily::Rawfile)
    );
    assert_eq!(
        sys_diagnostics(&visibility, &raw_calls, &ResourceLimits::default()).len(),
        0
    );
}

#[test]
fn rawfile_completion_navigates_nested_paths_within_the_querying_module() {
    let index = build_index(
        &inputs(
            &[entry_root(), feature_root()],
            &[
                "/p/entry/src/main/resources/rawfile/assets/logo.png",
                "/p/entry/src/main/resources/rawfile/assets/sub/deep.png",
                "/p/entry/src/main/resources/rawfile/root.txt",
                "/p/feature/src/main/resources/rawfile/other.txt",
            ],
            None,
        ),
        &ResourceLimits::default(),
    );
    let visibility = vis(&index, Some("entry"));
    let limits = ResourceLimits::default();

    // Root level: `assets` (directory) and `root.txt` (file), never `other.txt`
    // — a dependency's rawfile is not merged.
    let source = "const x = $rawfile('');";
    let found = calls(source);
    let outcome = rawfile_completion(&visibility, &found, caret_after(source, "(''"), &limits);
    let labels: Vec<&str> = outcome
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(labels, ["assets", "root.txt"], "{labels:?}");
    assert!(
        !outcome.is_incomplete,
        "a complete listing is not incomplete"
    );
    assert!(
        !outcome.items[0]
            .detail
            .as_deref()
            .expect("detail")
            .contains("rawfile · "),
        "assets is a directory"
    );

    // Inside `assets/`: the trailing slash is mid-navigation, not out of
    // bounds — completion lists its children.
    let source = "const x = $rawfile('assets/');";
    let found = calls(source);
    let outcome = rawfile_completion(&visibility, &found, caret_after(source, "assets/"), &limits);
    let labels: Vec<&str> = outcome
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(labels, ["logo.png", "sub"], "{labels:?}");

    // A partial segment replaces only the segment being typed.
    let source = "const x = $rawfile('assets/s');";
    let found = calls(source);
    let outcome = rawfile_completion(
        &visibility,
        &found,
        caret_after(source, "assets/s"),
        &limits,
    );
    let labels: Vec<&str> = outcome
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(labels, ["sub"]);
    let replaced = &source[outcome.replace];
    assert_eq!(replaced, "s", "only the typed segment is replaced");

    // Definition navigates to the file itself.
    let source = "const x = $rawfile('assets/sub/deep.png');";
    let found = calls(source);
    let locations = rawfile_definition(&visibility, &found, caret_after(source, "deep.png"));
    assert_eq!(locations.len(), 1);
    assert_eq!(
        locations[0].file,
        PathBuf::from("/p/entry/src/main/resources/rawfile/assets/sub/deep.png")
    );
}

#[test]
fn out_of_bounds_rawfile_paths_complete_nothing_and_are_diagnosed() {
    let index = build_index(
        &inputs(
            &[entry_root()],
            &["/p/entry/src/main/resources/rawfile/assets/logo.png"],
            None,
        ),
        &ResourceLimits::default(),
    );
    let visibility = vis(&index, Some("entry"));
    let limits = ResourceLimits::default();

    for (spelling, issue) in [
        ("../secret", "escapes"),
        ("/etc/passwd", "absolute"),
        ("assets//logo.png", "illegal"),
    ] {
        let source = format!("const x = $rawfile('{spelling}');");
        let found = calls(&source);
        let diagnostics = rawfile_diagnostics(&visibility, &found, &limits);
        assert_eq!(diagnostics.len(), 1, "{spelling}: {diagnostics:?}");
        assert_eq!(diagnostics[0].code, "rawfile-invalid", "{spelling}");

        let outcome =
            rawfile_completion(&visibility, &found, caret_after(&source, spelling), &limits);
        assert!(outcome.items.is_empty(), "{spelling} completes nothing");
        assert!(
            outcome.degraded.iter().any(|r| r.contains(issue)),
            "{spelling}: {:?} should mention the {issue} shape",
            outcome.degraded
        );
    }
}

#[test]
fn shadowed_and_dynamic_calls_answer_nothing() {
    let index = build_index(
        &inputs(
            &[entry_root()],
            &["/p/entry/src/main/resources/rawfile/avatar.PNG"],
            Some(sys_table(Vec::new())),
        ),
        &ResourceLimits::default(),
    );
    let visibility = vis(&index, Some("entry"));
    let limits = ResourceLimits::default();

    // A parameter binding named `$rawfile` shadows the global: the call is not
    // a rawfile reference at all, so the complete listing must not diagnose it
    // and completion must not answer it.
    let source = "function f($rawfile: (s: string) => string) { return $rawfile('gone.bin'); }";
    let found = calls(source);
    assert!(found[0].shadowed, "the reader marks the shadowed call");
    assert!(rawfile_diagnostics(&visibility, &found, &limits).is_empty());
    assert!(
        rawfile_completion(
            &visibility,
            &found,
            caret_after(source, "gone.bin"),
            &limits
        )
        .items
        .is_empty()
    );
    assert!(call_family(&found, caret_after(source, "gone.bin")).is_none());

    // The same for `$r` and `sys.*`: a local `$r` is not a system reference.
    let source = "function f($r: (s: string) => string) { return $r('sys.color.absent'); }";
    let found = calls(source);
    assert!(sys_diagnostics(&visibility, &found, &limits).is_empty());

    // Dynamic arguments are never resolved or diagnosed.
    let source = "const n = 'x';\nconst y = $rawfile(n);";
    let found = calls(source);
    assert!(rawfile_diagnostics(&visibility, &found, &limits).is_empty());
    let source = "const y = $rawfile(`gone.bin`);";
    let found = calls(source);
    assert!(rawfile_diagnostics(&visibility, &found, &limits).is_empty());
    assert!(
        rawfile_completion(&visibility, &found, caret_after(source, "gone"), &limits)
            .items
            .is_empty()
    );
    let source = "const y = $r(`sys.color.${n}`);";
    let found = calls(source);
    assert!(sys_diagnostics(&visibility, &found, &limits).is_empty());
}

#[test]
fn rebuild_after_reload_clears_stale_sys_and_rawfile_inputs() {
    // Generation one publishes a complete SDK table and a rawfile file.
    let first = build_index(
        &inputs(
            &[entry_root()],
            &["/p/entry/src/main/resources/rawfile/avatar.PNG"],
            Some(sys_table(vec![decl(
                SysResourceKind::Color,
                "present",
                Some("#fff"),
            )])),
        ),
        &ResourceLimits::default(),
    );
    let visibility = vis(&first, Some("entry"));
    assert!(
        !sys_definition(
            &visibility,
            &calls("const x = $r('sys.color.present');"),
            TextPosition::new(24),
        )
        .is_empty()
    );

    // Generation two: the SDK surface was withdrawn and the rawfile file was
    // deleted. Queries must not answer from generation one's facts.
    let second = build_index(
        &inputs(
            &[entry_root()],
            &["/p/entry/src/main/resources/base/element/string.json"],
            None,
        ),
        &ResourceLimits::default(),
    );
    let visibility = vis(&second, Some("entry"));
    let sys_calls = calls("const x = $r('sys.color.present');");
    assert!(
        second
            .sys()
            .resolve(&SysResourceId::new(SysResourceKind::Color, "present"))
            .is_none(),
        "the withdrawn SDK declaration is not carried over"
    );
    assert!(
        sys_definition(&visibility, &sys_calls, TextPosition::new(24)).is_empty(),
        "no stale definition"
    );
    assert!(
        sys_diagnostics(&visibility, &sys_calls, &ResourceLimits::default()).is_empty(),
        "and no false absent claim over the now-missing surface"
    );
    let raw_calls = calls("const x = $rawfile('avatar.PNG');");
    assert!(
        second.rawfile().resolve("avatar.PNG").is_none(),
        "the deleted rawfile is not carried over"
    );
    assert!(
        rawfile_diagnostics(&visibility, &raw_calls, &ResourceLimits::default()).is_empty(),
        "and its absence over a now-Missing surface is unknown, never a claim"
    );
}

#[test]
fn a_file_budget_makes_the_rawfile_surface_partially_known() {
    let index = build_index(
        &inputs(
            &[entry_root()],
            &[
                "/p/entry/src/main/resources/rawfile/assets/x.png",
                "/p/entry/src/main/resources/rawfile/assets/y.png",
                "/p/entry/src/main/resources/rawfile/avatar.PNG",
            ],
            None,
        ),
        &ResourceLimits {
            max_files: 1,
            ..ResourceLimits::default()
        },
    );
    assert!(
        !index.rawfile().completeness().is_complete(),
        "the truncated scan is observable"
    );
    // `avatar.PNG` was never reached: a not-found over a truncated listing is
    // suppressed, not reported.
    let source = "const x = $rawfile('avatar.PNG');";
    let found = calls(source);
    let visibility = vis(&index, Some("entry"));
    assert!(rawfile_diagnostics(&visibility, &found, &ResourceLimits::default()).is_empty());
    let hover =
        rawfile_hover(&visibility, &found, caret_after(source, "avatar.PNG")).expect("hover");
    assert!(
        hover
            .degraded
            .iter()
            .any(|reason| reason.contains("rawfile surface: partial")),
        "{:?}",
        hover.degraded
    );
}

#[test]
fn rawfile_completion_respects_the_budget_observably() {
    let index = build_index(
        &inputs(
            &[entry_root()],
            &[
                "/p/entry/src/main/resources/rawfile/a.txt",
                "/p/entry/src/main/resources/rawfile/b.txt",
                "/p/entry/src/main/resources/rawfile/c.txt",
            ],
            None,
        ),
        &ResourceLimits::default(),
    );
    let visibility = vis(&index, Some("entry"));
    let source = "const x = $rawfile('');";
    let found = calls(source);
    let outcome = rawfile_completion(
        &visibility,
        &found,
        caret_after(source, "(''"),
        &ResourceLimits {
            max_completions: 2,
            ..ResourceLimits::default()
        },
    );
    assert_eq!(outcome.items.len(), 2);
    assert!(outcome.is_incomplete, "a capped list says so");
    assert!(
        outcome
            .degraded
            .iter()
            .any(|reason| reason.contains("completion budget")),
        "{:?}",
        outcome.degraded
    );
}

#[test]
fn sys_names_complete_under_a_known_kind_and_the_namespace_under_dot() {
    let index = build_index(
        &inputs(
            &[entry_root()],
            &[],
            Some(sys_table(vec![
                decl(SysResourceKind::Color, "ohos_id_blue", None),
                decl(SysResourceKind::Color, "ohos_id_red", None),
            ])),
        ),
        &ResourceLimits::default(),
    );
    let visibility = vis(&index, Some("entry"));
    let limits = ResourceLimits::default();

    let source = "const x = $r('sys.');";
    let outcome = r_completion(
        &visibility,
        &calls(source),
        caret_after(source, "sys."),
        &limits,
    );
    let labels: Vec<&str> = outcome
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert!(labels.contains(&"color"), "{labels:?}");

    let source = "const x = $r('sys.color.ohos_id_');";
    let outcome = r_completion(
        &visibility,
        &calls(source),
        caret_after(source, "ohos_id_"),
        &limits,
    );
    let labels: Vec<&str> = outcome
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(labels, ["ohos_id_blue", "ohos_id_red"], "{labels:?}");
    assert!(
        !outcome.is_incomplete,
        "a complete SDK table is not incomplete"
    );

    // The same query over an unpublished surface marks the answer incomplete.
    let empty = build_index(
        &inputs(&[entry_root()], &[], None),
        &ResourceLimits::default(),
    );
    let visibility = vis(&empty, Some("entry"));
    let outcome = r_completion(
        &visibility,
        &calls(source),
        caret_after(source, "ohos_id_"),
        &limits,
    );
    assert!(outcome.items.is_empty());
    assert!(outcome.is_incomplete);
    assert!(
        outcome
            .degraded
            .iter()
            .any(|reason| reason.contains("system-resource surface: missing")),
        "{:?}",
        outcome.degraded
    );
}

#[test]
fn parse_boundaries_are_exhaustive_for_both_families() {
    // The sys parse's documented failure modes (syntax table support column).
    assert_eq!(
        parse_sys_reference("sys"),
        SysResourceRefParse::NotSystemResource
    );
    assert_eq!(
        parse_sys_reference("sys."),
        SysResourceRefParse::NotSystemResource,
        "an empty kind is not a kind"
    );
    assert_eq!(
        parse_sys_reference("sys.media.icon"),
        SysResourceRefParse::Static(SysResourceId::new(SysResourceKind::Media, "icon"))
    );
    // The rawfile parse's documented failure modes.
    for (spelling, expected) in [
        ("", RawfileRefParse::Empty),
        ("a", RawfileRefParse::Rel("a".to_string())),
        ("a/b/../c", RawfileRefParse::Escaping),
        ("./x", RawfileRefParse::Escaping),
    ] {
        assert_eq!(parse_rawfile_reference(spelling), expected, "{spelling}");
    }
    // A non-rawfile path never enters the rawfile index: media files of the
    // same name stay a different resource kind.
    let index = build_index(
        &inputs(
            &[entry_root()],
            &[
                "/p/entry/src/main/resources/base/media/logo.png",
                "/p/entry/src/main/resources/rawfile/assets/logo.png",
            ],
            None,
        ),
        &ResourceLimits::default(),
    );
    assert!(index.rawfile().resolve("logo.png").is_none());
    assert!(index.rawfile().resolve("assets/logo.png").is_some());
}

#[test]
fn equal_rawfile_paths_keep_each_modules_file_in_every_query() {
    let first = "/p/entry/src/main/resources/rawfile/index.html";
    let second = "/p/feature/src/main/resources/rawfile/index.html";
    let index = build_index(
        &inputs(&[entry_root(), feature_root()], &[first, second], None),
        &ResourceLimits::default(),
    );
    let source = "const x = $rawfile('index.html');";
    let found = calls(source);
    let caret = caret_after(source, "index.html");
    for (module, expected) in [("entry", first), ("feature", second)] {
        let visibility = vis(&index, Some(module));
        assert!(rawfile_diagnostics(&visibility, &found, &ResourceLimits::default()).is_empty());
        assert_eq!(
            rawfile_resolve(&visibility, &found, caret)
                .unwrap()
                .entry
                .unwrap()
                .file,
            PathBuf::from(expected)
        );
        assert_eq!(
            rawfile_definition(&visibility, &found, caret)[0].file,
            PathBuf::from(expected)
        );
        assert!(
            rawfile_hover(&visibility, &found, caret)
                .unwrap()
                .markdown
                .contains(module)
        );
        let prefix = "const x = $rawfile('ind');";
        let result = rawfile_completion(
            &visibility,
            &calls(prefix),
            caret_after(prefix, "ind"),
            &ResourceLimits::default(),
        );
        assert_eq!(result.items.len(), 1);
    }
    let rebuilt = build_index(
        &inputs(&[entry_root(), feature_root()], &[first], None),
        &ResourceLimits::default(),
    );
    let visibility = vis(&rebuilt, Some("feature"));
    assert_eq!(
        rawfile_diagnostics(&visibility, &found, &ResourceLimits::default()).len(),
        1
    );
    assert!(
        rawfile_definition(&visibility, &found, caret).is_empty(),
        "another module cannot satisfy a deleted local rawfile"
    );
    assert!(rawfile_definition(&vis(&index, None), &found, caret).is_empty());
}

#[test]
fn app_and_dependency_rawfiles_never_substitute_for_a_module() {
    let index = build_index(
        &inputs(
            &[
                ResourceRoot {
                    dir: PathBuf::from("/p/AppScope/resources"),
                    scope: ResourceScope::AppScope,
                },
                ResourceRoot {
                    dir: PathBuf::from("/p/oh_modules/pkg/resources"),
                    scope: ResourceScope::Dependency {
                        kind: arkts_lsp::resources::ResourceDependencyKind::Package,
                        name: "pkg".to_string(),
                    },
                },
            ],
            &[
                "/p/AppScope/resources/rawfile/index.html",
                "/p/oh_modules/pkg/resources/rawfile/index.html",
            ],
            None,
        ),
        &ResourceLimits::default(),
    );
    let source = "const x = $rawfile('index.html');";
    let found = calls(source);
    let caret = caret_after(source, "index.html");
    for module in [None, Some("entry")] {
        let visibility = vis(&index, module);
        assert!(
            rawfile_resolve(&visibility, &found, caret)
                .unwrap()
                .entry
                .is_none()
        );
        assert!(rawfile_definition(&visibility, &found, caret).is_empty());
        assert_eq!(
            rawfile_diagnostics(&visibility, &found, &ResourceLimits::default()).len(),
            1
        );
        let prefix = "const x = $rawfile('ind');";
        assert!(
            rawfile_completion(
                &visibility,
                &calls(prefix),
                caret_after(prefix, "ind"),
                &ResourceLimits::default()
            )
            .items
            .is_empty()
        );
    }
}
