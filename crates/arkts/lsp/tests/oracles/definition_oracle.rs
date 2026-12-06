//! The committed DevEco `standardIndex.js` definition oracle for.
//!
//! The baseline was recorded with DevEco 26.0.0.851 (bundle
//! `DS-261.23567.138.36.2600851`, standardIndex sha256
//! `9b189bd4…e535`, Node v24.14.1). The opt-in test spawns the same entry
//! through the committed standard-LSP driver; the default tests pin the
//! navigation answers the oracle adjudicated and the differential boundary the
//! lexical-leaf migration must keep.
//!
//! Oracle result: a merged `var` answers the **whole group** at every token
//! (second declaration, first declaration, and a use); a parameter beats a
//! same-scope function, and a function beats a same-scope `var`. Navigation
//! keeps the group-first `definition` answer and the whole group for
//! references/rename, which is the disclosed difference; its parameter/function
//! precedence matches the standard. Parameters and container-member uses are
//! not answerable by `def_at` (signature slots and non-lexical member reads),
//! so the lexical leaves stay on navigation and are registered as residual.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use arkts_lsp::analysis::semantics::{Absent, DeclarationSet, PARTIAL_SIGNATURE_SLOT};
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::lsp_projection::to_lsp_range;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::rename;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::text::{TextPosition, TextRange};
use arkts_lsp_test_support::coords::{offset_of, position_at};
use arkts_lsp_test_support::snapshot::snapshot_for;
use serde_json::{Value, json};

const BASELINE: &str = include_str!("../reference/lsp/definition_oracle_baseline.json");
const DRIVER: &str = "tests/reference/lsp/definition_oracle.js";
const URI: &str = "file:///workspace/project/entry/src/main/ets/page.ets";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: arkts_lsp::project::SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "definition-oracle".to_string(),
    })
}

fn range(start_line: u32, start_char: u32, end_line: u32, end_char: u32) -> lsp_types::Range {
    lsp_types::Range::new(
        lsp_types::Position::new(start_line, start_char),
        lsp_types::Position::new(end_line, end_char),
    )
}

fn baseline() -> Value {
    serde_json::from_str(BASELINE).expect("valid definition oracle baseline")
}

fn fixture<'a>(baseline: &'a Value, id: &str) -> &'a Value {
    baseline["fixtures"]
        .as_array()
        .expect("fixtures")
        .iter()
        .find(|fixture| fixture["id"] == id)
        .unwrap_or_else(|| panic!("fixture {id} is committed"))
}

fn expected_ranges(query: &Value) -> Vec<lsp_types::Range> {
    query["expected"]
        .as_array()
        .expect("expected ranges")
        .iter()
        .map(|range| {
            let values: Vec<u64> = range
                .as_array()
                .expect("quad")
                .iter()
                .map(|value| value.as_u64().expect("u64"))
                .collect();
            range_from_values(&values)
        })
        .collect()
}

fn query<'a>(fixture: &'a Value, label: &str) -> &'a Value {
    fixture["queries"]
        .as_array()
        .expect("queries")
        .iter()
        .find(|query| query["label"] == label)
        .unwrap_or_else(|| panic!("query {label} is committed"))
}

/// The committed baseline is complete, names the exact DevEco build, and
/// records the standard's whole-group answer for merged `var`.
#[test]
fn committed_definition_oracle_baseline_is_complete_and_versioned() {
    let baseline = baseline();
    assert_eq!(baseline["schemaVersion"], 1);
    assert_eq!(baseline["reference"]["devecoVersion"], "26.0.0.851");
    assert_eq!(
        baseline["reference"]["devecoBundle"],
        "DS-261.23567.138.36.2600851"
    );
    assert_eq!(
        baseline["reference"]["standardIndexSha256"],
        "9b189bd4e50ffbd640ff4643af855dcc527061e0b4289c78b81b66400952e535"
    );
    assert_eq!(baseline["reference"]["node"], "v24.14.1");
    let fixtures = baseline["fixtures"].as_array().expect("fixtures");
    assert_eq!(fixtures.len(), 4, "A1/A5/B1/B3 baselines");
    assert_eq!(
        fixtures
            .iter()
            .map(|fixture| fixture["id"].as_str().expect("fixture id"))
            .collect::<Vec<_>>(),
        ["A1", "A5", "B1", "B3"]
    );
    for fixture in fixtures {
        assert!(fixture["source"].as_str().is_some());
        assert!(!fixture["queries"].as_array().expect("queries").is_empty());
        for query in fixture["queries"].as_array().expect("queries") {
            assert_eq!(
                expected_ranges(query).len(),
                query["expected"].as_array().expect("expected").len()
            );
        }
    }

    // The standard answers every merged-var token with the whole group: two
    // declarations in A1, three in A5. This is the recorded baseline fact the
    // navigation adjudication below compares against.
    let a1 = fixture(&baseline, "A1");
    for label in ["second-decl", "first-decl", "use"] {
        assert_eq!(
            expected_ranges(query(a1, label)),
            vec![range(0, 4, 0, 9), range(1, 4, 1, 9)],
            "A1 {label}: standard returns the whole merged group"
        );
    }
    let a5 = fixture(&baseline, "A5");
    for label in ["third-decl", "use"] {
        assert_eq!(
            expected_ranges(query(a5, label)),
            vec![range(0, 4, 0, 9), range(1, 4, 1, 9), range(2, 4, 2, 9)],
            "A5 {label}: standard returns the whole merged group"
        );
    }
}

/// Navigation keeps the group-first `definition` answer and the whole group for
/// references/rename (the disclosed difference from the standard's whole-group
/// definition), and its parameter/function precedence matches the standard.
#[test]
fn navigation_answers_match_the_recorded_oracle_adjudication() {
    let baseline = baseline();

    // A1: merged var, second declaration token.
    let a1 = fixture(&baseline, "A1");
    let source = a1["source"].as_str().expect("source");
    let snapshot = snapshot_for(project(), URI, source);
    let second = position_at(source, offset_of(source, "state", 1));
    assert_eq!(
        definition(&snapshot, URI, second).map(|location| location.range),
        Some(range(0, 4, 0, 9)),
        "navigation definition answers the group's first declaration; standard {expected:?}",
        expected = expected_ranges(query(a1, "second-decl"))
    );
    let refs = references(&snapshot, URI, second, true);
    let mut ranges: Vec<lsp_types::Range> = refs.iter().map(|location| location.range).collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    assert_eq!(
        ranges,
        vec![range(0, 4, 0, 9), range(1, 4, 1, 9), range(2, 25, 2, 30)],
        "references include both declarations and the use (the whole group)"
    );
    let edit = rename(&snapshot, URI, second, "renamed")
        .expect("rename succeeds")
        .expect("rename has an edit");
    let changed: Vec<lsp_types::Range> = edit
        .changes
        .expect("per-document changes")
        .into_values()
        .flatten()
        .map(|edit| edit.range)
        .collect();
    assert_eq!(
        changed.len(),
        3,
        "rename rewrites both declarations and the use"
    );

    // A5: three declarations, third token.
    let a5 = fixture(&baseline, "A5");
    let source = a5["source"].as_str().expect("source");
    let snapshot = snapshot_for(project(), URI, source);
    let third = position_at(source, offset_of(source, "state", 2));
    assert_eq!(
        definition(&snapshot, URI, third).map(|location| location.range),
        Some(range(0, 4, 0, 9)),
        "navigation definition still answers the group's first declaration"
    );
    assert_eq!(
        references(&snapshot, URI, third, true).len(),
        4,
        "three declarations plus the use"
    );

    // B1: the parameter wins over the same-scope function on both sides.
    let b1 = fixture(&baseline, "B1");
    let source = b1["source"].as_str().expect("source");
    let snapshot = snapshot_for(project(), URI, source);
    let parameter = expected_ranges(query(b1, "use"));
    assert_eq!(parameter, vec![range(0, 11, 0, 12)]);
    let use_position = position_at(source, offset_of(source, "x", 2));
    assert_eq!(
        definition(&snapshot, URI, use_position).map(|location| location.range),
        Some(parameter[0]),
        "navigation answers the parameter, matching the standard"
    );
    for (label, offset) in [
        ("param-token", offset_of(source, "x", 0)),
        ("function-token", offset_of(source, "x", 1)),
    ] {
        assert_eq!(
            definition(&snapshot, URI, position_at(source, offset)).map(|location| location.range),
            Some(expected_ranges(query(b1, label))[0]),
            "B1 {label}: navigation matches the standard"
        );
    }

    // B3: the function wins over the same-scope var on both sides.
    let b3 = fixture(&baseline, "B3");
    let source = b3["source"].as_str().expect("source");
    let snapshot = snapshot_for(project(), URI, source);
    let function = expected_ranges(query(b3, "use"));
    assert_eq!(function, vec![range(1, 9, 1, 10)]);
    let use_position = position_at(source, offset_of(source, "f", 2));
    assert_eq!(
        definition(&snapshot, URI, use_position).map(|location| location.range),
        Some(function[0]),
        "navigation answers the function, matching the standard"
    );
    for (label, occurrence) in [("var-token", 0), ("function-token", 1)] {
        let offset = offset_of(source, "f", occurrence);
        assert_eq!(
            definition(&snapshot, URI, position_at(source, offset)).map(|location| location.range),
            Some(expected_ranges(query(b3, label))[0]),
            "B3 {label}: navigation matches the standard"
        );
    }
}

/// The migration boundary the oracle does not remove: ordinary non-merged
/// leaves are answer-equivalent to `def_at`/`site_of`; parameters, container
/// member uses, and a merged group's declaration tokens are not, so the
/// `resolve_bare` lexical leaves stay on navigation and are registered.
#[test]
fn lexical_leaf_differential_records_the_migration_boundary() {
    // Ordinary declaration and use: `def_at` names exactly the declaration
    // `definition` answers, and the handle round-trips through `site_of`.
    let source = "const value = 1;\nconst read = value;\n";
    let snapshot = snapshot_for(project(), URI, source);
    let file = snapshot.file_id(URI).expect("the fixture is published");
    let doc = snapshot.document(URI).expect("the fixture document");
    for occurrence in [0, 1] {
        let offset = offset_of(source, "value", occurrence);
        let at = TextPosition::new(u32::try_from(offset).expect("fits"));
        let DeclarationSet::One(def) = snapshot.semantics().def_at(file, at) else {
            panic!("an ordinary declaration/use is one declaration");
        };
        assert_eq!(
            definition(&snapshot, URI, position_at(source, offset)).map(|location| location.range),
            Some(to_lsp_range(doc, def.site().name_range)),
            "ordinary leaves answer the same declaration on both axes"
        );
        assert_eq!(snapshot.semantics().site_of(&def), Some(def.site()));
        assert_eq!(
            snapshot.semantics().def_at_name(def.site()).as_ref(),
            Some(&def)
        );
    }

    // Parameters: `def_at` answers a signature slot (the outline tree does not
    // hold it) at both the declaration token and the use; navigation answers
    // the parameter. Not replaceable.
    let source = "function f(x: number) { return x; }\n";
    let snapshot = snapshot_for(project(), URI, source);
    let file = snapshot.file_id(URI).expect("the fixture is published");
    let doc = snapshot.document(URI).expect("the fixture document");
    for occurrence in [0, 1] {
        let offset = offset_of(source, "x", occurrence);
        let at = TextPosition::new(u32::try_from(offset).expect("fits"));
        assert_eq!(
            snapshot.semantics().def_at(file, at),
            DeclarationSet::Absent(Absent::Partial(PARTIAL_SIGNATURE_SLOT)),
            "parameters are not outline declaration records"
        );
        assert_eq!(
            definition(&snapshot, URI, position_at(source, offset)).map(|location| location.range),
            Some(to_lsp_range(
                doc,
                TextRange::new(TextPosition::new(11), TextPosition::new(12))
            )),
            "navigation still answers the parameter"
        );
    }

    // Container members: a namespace member's use is a container read, not a
    // binder/outline lookup; `def_at` has no answer, navigation does.
    let source = "namespace route {\n  const unit = 1;\n  const other = unit;\n}\n";
    let snapshot = snapshot_for(project(), URI, source);
    let file = snapshot.file_id(URI).expect("the fixture is published");
    let doc = snapshot.document(URI).expect("the fixture document");
    let use_offset = offset_of(source, "unit", 1);
    assert_eq!(
        snapshot.semantics().def_at(
            file,
            TextPosition::new(u32::try_from(use_offset).expect("fits"))
        ),
        DeclarationSet::Absent(Absent::NoBinding),
        "namespace members are not lexical bindings"
    );
    let member = range(1, 8, 1, 12);
    assert_eq!(
        definition(&snapshot, URI, position_at(source, use_offset)).map(|location| location.range),
        Some(member),
        "navigation answers the container member"
    );
    assert_eq!(
        to_lsp_range(
            doc,
            TextRange::new(TextPosition::new(26), TextPosition::new(30))
        ),
        member
    );

    // A class member read by name alone: same split (the member is a
    // document-symbol projection, not a binder binding).
    let source = "class Box { size = 1; read(): number { return size; } }\n";
    let snapshot = snapshot_for(project(), URI, source);
    let file = snapshot.file_id(URI).expect("the fixture is published");
    let doc = snapshot.document(URI).expect("the fixture document");
    let use_offset = offset_of(source, "size", 1);
    assert_eq!(
        snapshot.semantics().def_at(
            file,
            TextPosition::new(u32::try_from(use_offset).expect("fits"))
        ),
        DeclarationSet::Absent(Absent::NoBinding),
        "a bare member read is not a lexical binding"
    );
    assert_eq!(
        definition(&snapshot, URI, position_at(source, use_offset)).map(|location| location.range),
        Some(to_lsp_range(
            doc,
            TextRange::new(TextPosition::new(12), TextPosition::new(16))
        )),
        "navigation answers the member declaration"
    );

    // A merged group's declaration token: `def_at` answers that token's own
    // single declaration, while navigation keeps the group identity.
    let source = "var state = 1;\nvar state = 2;\nfunction read() { return state; }\n";
    let snapshot = snapshot_for(project(), URI, source);
    let file = snapshot.file_id(URI).expect("the fixture is published");
    let doc = snapshot.document(URI).expect("the fixture document");
    let second_offset = offset_of(source, "state", 1);
    let DeclarationSet::One(def) = snapshot.semantics().def_at(
        file,
        TextPosition::new(u32::try_from(second_offset).expect("fits")),
    ) else {
        panic!("the second declaration token answers its own single site");
    };
    assert_eq!(
        to_lsp_range(doc, def.site().name_range),
        range(1, 4, 1, 9),
        "def_at keeps the per-token declaration identity"
    );
    assert_eq!(
        definition(&snapshot, URI, position_at(source, second_offset))
            .map(|location| location.range),
        Some(range(0, 4, 0, 9)),
        "navigation keeps the merged group's first declaration"
    );

    // A use of the merged group: `def_at` answers the whole group, navigation
    // projects the group's first token.
    let use_offset = offset_of(source, "state", 2);
    let DeclarationSet::Merged(group) = snapshot.semantics().def_at(
        file,
        TextPosition::new(u32::try_from(use_offset).expect("fits")),
    ) else {
        panic!("a merged use answers the group");
    };
    assert_eq!(group.len(), 2);
    assert_eq!(
        definition(&snapshot, URI, position_at(source, use_offset)).map(|location| location.range),
        Some(range(0, 4, 0, 9))
    );
}

fn run_driver(root: &Path, request: &Value) -> Value {
    let node = root.join("tools/node/bin/node");
    let entry = root.join("plugins/openharmony/ace-server/out/standardIndex/index.js");
    let sdk = root.join("sdk");
    let project =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/project/minimal-valid/project");
    let driver = Path::new(env!("CARGO_MANIFEST_DIR")).join(DRIVER);
    let mut child = Command::new(node)
        .arg(driver)
        .arg("--entry")
        .arg(entry)
        .arg("--project")
        .arg(project)
        .arg("--sdk")
        .arg(sdk)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn standardIndex definition oracle");
    child
        .stdin
        .take()
        .expect("driver stdin")
        .write_all(request.to_string().as_bytes())
        .expect("write driver request");
    let output = child
        .wait_with_output()
        .expect("wait for definition oracle");
    assert!(
        output.status.success(),
        "definition oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid definition oracle JSON")
}

/// Opt-in, matching `tests/oracles/standard_lsp.rs`: only runs when
/// `HAPX_DEVECO_ROOT` names the DevEco `Contents` directory. The default suite
/// checks the committed baseline instead, so a missing DevEco never fails.
#[test]
#[ignore = "requires HAPX_DEVECO_ROOT and starts DevEco standardIndex.js"]
fn standard_definition_matches_the_committed_oracle_baseline() {
    let root = std::env::var_os("HAPX_DEVECO_ROOT")
        .map(PathBuf::from)
        .expect("set HAPX_DEVECO_ROOT to DevEco Studio.app/Contents");
    let baseline = baseline();
    for fixture in baseline["fixtures"].as_array().expect("fixtures") {
        let relative_path = fixture["relativePath"].as_str().expect("relative path");
        let queries: Vec<Value> = fixture["queries"]
            .as_array()
            .expect("queries")
            .iter()
            .map(|query| {
                json!({
                    "label": query["label"],
                    "line": query["line"],
                    "character": query["character"],
                })
            })
            .collect();
        let request = json!({
            "relativePath": relative_path,
            "source": fixture["source"],
            "waitMs": 1500,
            "queries": queries,
        });
        let response = run_driver(&root, &request);
        assert_eq!(
            response["definitionProvider"],
            json!(true),
            "{}: standardIndex advertises definition",
            fixture["id"]
        );
        let results = response["results"].as_array().expect("results");
        assert_eq!(
            results.len(),
            queries.len(),
            "{}: one response per query",
            fixture["id"]
        );
        for (query, result) in fixture["queries"]
            .as_array()
            .expect("queries")
            .iter()
            .zip(results)
        {
            let expected = expected_ranges(query);
            let response = &result["response"];
            let locations: Vec<&Value> = match response {
                Value::Array(items) => items.iter().collect(),
                Value::Object(_) => vec![response],
                Value::Null => Vec::new(),
                other => panic!("definition response is Location | Location[] | null: {other:?}"),
            };
            let actual: Vec<lsp_types::Range> = locations
                .iter()
                .map(|location| {
                    let start = &location["range"]["start"];
                    let end = &location["range"]["end"];
                    range(
                        u32::try_from(start["line"].as_u64().expect("line")).expect("u32"),
                        u32::try_from(start["character"].as_u64().expect("char")).expect("u32"),
                        u32::try_from(end["line"].as_u64().expect("line")).expect("u32"),
                        u32::try_from(end["character"].as_u64().expect("char")).expect("u32"),
                    )
                })
                .collect();
            assert_eq!(
                actual, expected,
                "{} {}: standardIndex target(s)",
                fixture["id"], query["label"]
            );
            for location in locations {
                let uri = location["uri"].as_str().expect("location uri");
                assert!(
                    uri.ends_with(relative_path),
                    "{} {}: target uri {uri} names {relative_path}",
                    fixture["id"],
                    query["label"]
                );
            }
        }
    }
}

fn range_from_values(values: &[u64]) -> lsp_types::Range {
    range(
        u32::try_from(values[0]).expect("u32"),
        u32::try_from(values[1]).expect("u32"),
        u32::try_from(values[2]).expect("u32"),
        u32::try_from(values[3]).expect("u32"),
    )
}
