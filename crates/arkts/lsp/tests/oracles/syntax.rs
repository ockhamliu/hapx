//! Optional comparison against the customized TypeScript parser shipped by
//! DevEco. Normal test runs only validate the driver contract and never read
//! a user installation. Set `HAPX_DEVECO_ROOT` and run the ignored test to
//! exercise the external oracle.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const DRIVER: &str = include_str!("../reference/syntax/typescript_syntax_oracle.js");
// The frozen reference requests. Their bytes are what the blessed baselines
// pin (`requestSha256`), so the oracle reads them directly; the executable
// corpus is the frozen JSON syntax manifest beside these reference files.
const CASES: &str = include_str!("../reference/syntax/syntax_cases.json");
const BASELINE: &str = include_str!("../reference/syntax/syntax_baseline.json");
const POSITIVE_CASES: &str = include_str!("../reference/syntax/positive_syntax_cases.json");
const POSITIVE_BASELINE: &str = include_str!("../reference/syntax/positive_syntax_baseline.json");

fn oracle_paths(root: &Path) -> (PathBuf, PathBuf) {
    (
        root.join("tools/node/bin/node"),
        root.join("plugins/openharmony/ace-server/node_modules/typescript/lib/typescript.js"),
    )
}

fn run_oracle(node: &Path, typescript: &Path, request: &str) -> Value {
    let driver = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/reference/syntax/typescript_syntax_oracle.js");
    let mut child = Command::new(node)
        .arg(driver)
        .arg(typescript)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn DevEco syntax oracle");
    child
        .stdin
        .take()
        .expect("oracle stdin")
        .write_all(request.as_bytes())
        .expect("write oracle request");
    let output = child.wait_with_output().expect("wait for syntax oracle");
    assert!(
        output.status.success(),
        "oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid oracle JSON")
}

fn assert_tree_node(node: &Value) {
    assert!(node["kind"].is_string(), "node kind: {node}");
    for edge in ["start", "end"] {
        assert!(node[edge]["line"].is_u64(), "node {edge}: {node}");
        assert!(node[edge]["character"].is_u64(), "node {edge}: {node}");
    }
    for child in node["children"].as_array().expect("node children") {
        assert_tree_node(child);
    }
}

#[test]
fn syntax_oracle_driver_has_a_versioned_json_contract() {
    assert!(DRIVER.contains("schemaVersion: 1"));
    assert!(DRIVER.contains("ts.ScriptKind.ETS"));
    assert!(DRIVER.contains("sourceFile.parseDiagnostics"));
    assert!(DRIVER.contains("compilerSha256"));
    assert!(!DRIVER.contains("aceProject/"));
}

#[test]
fn committed_syntax_baseline_is_complete_and_matches_its_manifest() {
    let request: Value = serde_json::from_str(CASES).expect("valid syntax case manifest");
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid syntax baseline");

    assert_eq!(request["schemaVersion"], 1);
    assert_eq!(baseline["schemaVersion"], 1);
    // The recovery baseline was re-blessed with the only DevEco install on the
    // re-blessing host. The positive baseline below
    // was not re-blessed — the driver fix cannot reach its `top-level` tree mode
    // — so the two files name the install each was blessed from. The compiler
    // hash is pinned too, because the compiler is what decides what the tree
    // data means: it is unchanged from the 26.0.0.821 install, so the
    // re-blessed trees are that parser's output and not a new parser's.
    assert_eq!(baseline["reference"]["devecoVersion"], "26.0.0.851");
    assert_eq!(
        baseline["reference"]["standardIndexSha256"],
        "9b189bd4e50ffbd640ff4643af855dcc527061e0b4289c78b81b66400952e535"
    );
    assert_eq!(
        baseline["reference"]["compilerSha256"],
        "a5edb97fa194adb6a0cb4dd45ec924371c98982e051303c580dec3721169d514"
    );
    assert_eq!(baseline["reference"]["compilerVersion"], "4.9.5");
    assert_eq!(baseline["reference"]["syntaxKindCount"], 365);

    let request_hash = format!("{:x}", Sha256::digest(CASES.as_bytes()));
    assert_eq!(baseline["requestSha256"], request_hash);

    let cases = request["cases"].as_array().expect("syntax cases");
    let results = baseline["results"].as_array().expect("baseline results");
    assert_eq!(cases.len(), 71);
    assert_eq!(results.len(), cases.len());

    let mut ids = std::collections::BTreeSet::new();
    let mut categories = std::collections::BTreeSet::new();
    for (case, result) in cases.iter().zip(results) {
        let id = case["id"].as_str().expect("case id");
        assert!(ids.insert(id), "duplicate case id: {id}");
        categories.insert(case["category"].as_str().expect("case category"));
        assert_eq!(result["id"], id);
        for diagnostic in result["diagnostics"].as_array().expect("diagnostics") {
            assert!(diagnostic["code"].is_u64(), "diagnostic code: {id}");
            assert_eq!(diagnostic["category"], "Error");
            assert!(
                diagnostic["message"].is_string(),
                "diagnostic message: {id}"
            );
            for edge in ["start", "end"] {
                assert!(diagnostic[edge]["line"].is_u64(), "{id} {edge} line");
                assert!(
                    diagnostic[edge]["character"].is_u64(),
                    "{id} {edge} character"
                );
            }
        }
        for statement in result["statements"].as_array().expect("statements") {
            assert_tree_node(statement);
        }
    }
    assert_eq!(
        categories,
        [
            "arkui",
            "declaration",
            "expression",
            "lexical",
            "statement",
            "type"
        ]
        .into_iter()
        .collect()
    );
}

/// The committed recovery trees record **every** child of every node, not only
/// the first one.
///
/// `summarizeNode` handed `ts.forEachChild` a concise-body callback whose value
/// was `Array.prototype.push`'s return — always truthy — and TypeScript walks a
/// node with `visitNode(a) || visitNode(b) || ...`, so the walk stopped at the
/// first child. Every committed summary therefore had at most one child per
/// node and could not constrain any tree shape. This test reads the committed
/// baseline, so it needs no DevEco install and runs in normal CI, and it pins
/// the exact shapes the truncation erased:
///
/// * a `VariableDeclaration`'s initializer and the binary expression inside it;
/// * a type/interface member subtree — the member and its computed name, three
///   levels below the declaration — the regression point an independent review
///   of / named;
/// * the global one: some node carries more than one child, which no pre-fix
///   summary could do.
#[test]
fn committed_syntax_baseline_records_every_child_of_every_node() {
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid syntax baseline");
    let results = baseline["results"].as_array().expect("baseline results");

    fn result<'a>(results: &'a [Value], id: &str) -> &'a Value {
        results
            .iter()
            .find(|result| result["id"] == id)
            .unwrap_or_else(|| panic!("case {id} is in the baseline"))
    }
    fn statements(result: &Value) -> &Vec<Value> {
        result["statements"].as_array().expect("statements")
    }
    fn children(node: &Value) -> &Vec<Value> {
        node["children"].as_array().expect("node children")
    }
    fn kinds(node: &Value) -> Vec<&str> {
        children(node)
            .iter()
            .map(|child| child["kind"].as_str().expect("child kind"))
            .collect()
    }

    // `const value = 1 + ;` — the initializer is the declaration's second child,
    // and the binary expression's own operands are a third level of the shape.
    let truncated = result(results, "expr-missing-binary-operand");
    let statement = &statements(truncated)[0];
    assert_eq!(statement["kind"], "FirstStatement");
    let declaration_list = &children(statement)[0];
    assert_eq!(declaration_list["kind"], "VariableDeclarationList");
    let declaration = &children(declaration_list)[0];
    assert_eq!(declaration["kind"], "VariableDeclaration");
    assert_eq!(
        kinds(declaration),
        ["Identifier", "BinaryExpression"],
        "the name and the initializer, not only the name: {declaration}"
    );
    let binary = &children(declaration)[1];
    assert_eq!(
        kinds(binary),
        ["FirstLiteralToken", "PlusToken", "Identifier"],
        "the operands the truncation erased: {binary}"
    );

    // `type Copy<T> = { [K keyof T]: T[K] };` — a member subtree four levels
    // below its declaration. The pre-fix summary stopped at the declaration's
    // name, so this whole chain was missing.
    let members = result(results, "type-mapped-missing-in");
    let mut node = &statements(members)[0];
    assert_eq!(node["kind"], "TypeAliasDeclaration");
    node = &children(node)[2];
    assert_eq!(node["kind"], "TypeLiteral");
    node = &children(node)[0];
    assert_eq!(node["kind"], "PropertySignature");
    node = &children(node)[0];
    assert_eq!(node["kind"], "ComputedPropertyName");
    assert_eq!(kinds(node), ["Identifier"], "the member's computed name");

    // The global guard: the pre-fix driver produced at most one child per node
    // for the whole corpus, so a single wider node is evidence the walk visits
    // every child.
    fn widest(node: &Value) -> usize {
        children(node)
            .iter()
            .map(widest)
            .fold(children(node).len(), usize::max)
    }
    let widest = results
        .iter()
        .flat_map(|result| statements(result).iter().map(widest))
        .max()
        .expect("the baseline has statements");
    assert!(
        widest >= 2,
        "a summary that visits only the first child can never produce a node with two children"
    );
}

#[test]
fn committed_positive_baseline_proves_every_shared_case_is_reference_valid() {
    let request: Value = serde_json::from_str(POSITIVE_CASES).expect("valid positive manifest");
    let baseline: Value = serde_json::from_str(POSITIVE_BASELINE).expect("valid positive baseline");

    assert_eq!(request["schemaVersion"], 1);
    assert_eq!(request["treeMode"], "top-level");
    assert_eq!(baseline["schemaVersion"], 1);
    // Deliberately still the pre- install: this suite's `top-level` tree
    // mode records no children, so the child-traversal fix cannot change a byte
    // of it (verified by re-running the fixed driver over this corpus: zero
    // nodes added, zero diagnostics changed). Re-blessing it would move the
    // recorded install identity for a file whose content did not move.
    assert_eq!(baseline["reference"]["devecoVersion"], "26.0.0.821");
    assert_eq!(
        baseline["reference"]["standardIndexSha256"],
        "7b95eac4b3247ad2aa19eb5bfdf82532cb4fee8bd86d1d686eebf29170dbcf41"
    );

    let request_hash = format!("{:x}", Sha256::digest(POSITIVE_CASES.as_bytes()));
    assert_eq!(baseline["requestSha256"], request_hash);
    let cases = request["cases"].as_array().expect("positive cases");
    let results = baseline["results"].as_array().expect("positive results");
    assert!(cases.len() >= 110, "positive reference corpus shrank");
    assert_eq!(results.len(), cases.len());

    let mut ids = std::collections::BTreeSet::new();
    for (case, result) in cases.iter().zip(results) {
        let id = case["id"].as_str().expect("case id");
        assert!(ids.insert(id), "duplicate positive case id: {id}");
        assert_eq!(result["id"], id);
        assert_eq!(result["diagnostics"], json!([]), "case: {id}");
        for statement in result["statements"].as_array().expect("statements") {
            assert_tree_node(statement);
            assert_eq!(statement["children"], json!([]), "top-level tree: {id}");
        }
    }
}

#[test]
#[ignore = "requires HAPX_DEVECO_ROOT pointing to a DevEco Studio Contents directory"]
fn customized_typescript_oracle_accepts_core_arkts_syntax() {
    let root = std::env::var_os("HAPX_DEVECO_ROOT")
        .map(PathBuf::from)
        .expect("set HAPX_DEVECO_ROOT to DevEco Studio.app/Contents");
    let (node, typescript) = oracle_paths(&root);
    assert!(node.is_file(), "missing DevEco Node executable: {node:?}");
    assert!(
        typescript.is_file(),
        "missing customized TypeScript: {typescript:?}"
    );

    // The last three cases exist to fail if `summarizeNode` ever returns to
    // stopping at a node's first child: a truncated walk cannot
    // reach a binary expression, a conditional expression, or an interface
    // member, because none of them is the first child of its parent.
    let request = json!({
        "components": ["Column", "Text"],
        "cases": [
            {"id": "struct", "source": "struct Model { id: number }"},
            {"id": "annotation", "source": "@interface Route { name: string = '' }"},
            {"id": "component", "source": "@Component struct Page { build() { Column() { Text('ok') } } }"},
            {"id": "asi", "source": "const first = 1\nconst second = 2"},
            {"id": "binary", "source": "const f = 1 + 2;"},
            {"id": "conditional", "source": "const f = c ? b : y => z;"},
            {"id": "interface-members", "source": "interface I { a: number; b(): void; }"}
        ]
    });
    let response = run_oracle(&node, &typescript, &request.to_string());
    assert_eq!(response["schemaVersion"], 1);
    assert_eq!(response["compilerVersion"], "4.9.5");
    assert_eq!(
        response["packageVersion"],
        "4.9.5-h1.AllScenario.devecostudio.r578"
    );
    assert_eq!(response["syntaxKindCount"], 365);
    let results = response["results"].as_array().expect("oracle results");
    assert_eq!(results.len(), 7);
    for result in results {
        assert_eq!(result["diagnostics"], json!([]), "case: {result}");
    }
    assert_eq!(results[0]["statements"][0]["kind"], "StructDeclaration");
    assert_eq!(results[1]["statements"][0]["kind"], "AnnotationDeclaration");

    // The kinds of a node's direct children, walking `path` first.
    fn kinds_at<'a>(response: &'a Value, case: usize, path: &[usize]) -> Vec<&'a str> {
        let mut node = &response["results"][case]["statements"][0];
        for index in path {
            node = &node["children"][*index];
        }
        node["children"]
            .as_array()
            .expect("children")
            .iter()
            .map(|child| child["kind"].as_str().expect("child kind"))
            .collect()
    }
    // `const f = 1 + 2;` — VariableDeclaration[Identifier, BinaryExpression],
    // and the binary expression's own operands.
    assert_eq!(
        kinds_at(&response, 4, &[0, 0]),
        ["Identifier", "BinaryExpression"],
        "the initializer is the declaration's second child: {response}"
    );
    assert_eq!(
        kinds_at(&response, 4, &[0, 0, 1]),
        ["FirstLiteralToken", "PlusToken", "FirstLiteralToken"]
    );
    // `const f = c ? b : y => z;` — the conditional is the initializer, and its
    // arrow function is one of its own children.
    assert_eq!(
        kinds_at(&response, 5, &[0, 0]),
        ["Identifier", "ConditionalExpression"]
    );
    assert_eq!(
        kinds_at(&response, 5, &[0, 0, 1]),
        [
            "Identifier",
            "QuestionToken",
            "Identifier",
            "ColonToken",
            "ArrowFunction"
        ]
    );
    // `interface I { a: number; b(): void; }` — both members, with their own
    // types, are direct children of the declaration.
    assert_eq!(
        kinds_at(&response, 6, &[]),
        ["Identifier", "PropertySignature", "MethodSignature"],
        "interface members were the shape a second independent review named: {response}"
    );
}

#[test]
#[ignore = "requires HAPX_DEVECO_ROOT and verifies the committed recovery baseline"]
fn committed_syntax_baseline_matches_installed_deveco_parser() {
    let root = std::env::var_os("HAPX_DEVECO_ROOT")
        .map(PathBuf::from)
        .expect("set HAPX_DEVECO_ROOT to DevEco Studio.app/Contents");
    let (node, typescript) = oracle_paths(&root);
    let actual = run_oracle(&node, &typescript, CASES);
    let expected: Value = serde_json::from_str(BASELINE).expect("valid syntax baseline");

    for key in [
        "compilerVersion",
        "packageVersion",
        "compilerSha256",
        "syntaxKindCount",
    ] {
        assert_eq!(actual[key], expected["reference"][key], "metadata: {key}");
    }
    assert_eq!(actual["compilerOptions"], expected["compilerOptions"]);
    assert_eq!(actual["results"], expected["results"]);
}

#[test]
#[ignore = "requires HAPX_DEVECO_ROOT and verifies the committed positive baseline"]
fn committed_positive_baseline_matches_installed_deveco_parser() {
    let root = std::env::var_os("HAPX_DEVECO_ROOT")
        .map(PathBuf::from)
        .expect("set HAPX_DEVECO_ROOT to DevEco Studio.app/Contents");
    let (node, typescript) = oracle_paths(&root);
    let actual = run_oracle(&node, &typescript, POSITIVE_CASES);
    let expected: Value = serde_json::from_str(POSITIVE_BASELINE).expect("valid positive baseline");

    for key in [
        "compilerVersion",
        "packageVersion",
        "compilerSha256",
        "syntaxKindCount",
    ] {
        assert_eq!(actual[key], expected["reference"][key], "metadata: {key}");
    }
    assert_eq!(actual["compilerOptions"], expected["compilerOptions"]);
    assert_eq!(actual["results"], expected["results"]);
}
