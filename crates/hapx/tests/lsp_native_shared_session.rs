// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Process-level acceptance for one native LSP session serving several
//! projects.
//!
//! Every test spawns the real `hapx serve lsp --experimental` binary over real
//! pipes with a hermetic environment (see `support/native.rs`): a tempdir roots
//! the toolchain store, cache and trace directories, and the fake toolchain
//! carries only an `sdk-pkg.json` — no Node and no ace-server entry. A session
//! that serves a project in that environment is proof the work ran in the one
//! native process, not in a per-project DevEco child.
//!
//! The suite pins:
//!
//! * one child PID serves four project worktrees and answers for each of them;
//! * byte-identical worktrees share one text/parse generation per distinct
//!   content (1 → 2 → 4 projects add reads for the new physical paths, never a
//!   parse or a unique byte; the background declaration-index preparation adds
//!   the project source's own parse once per content), while a worktree with
//!   different bytes adds only its own parse;
//! * two toolchains selected by per-project `.hapx/config.toml` keep two SDK
//!   models and two contexts;
//! * the full lifecycle: load → two queries in flight → unload A → query B →
//!   reload A (unsaved overlay kept) → unload all → shutdown/exit 0;
//! * a project twenty levels below the workspace is found by `didOpen` with
//!   `--scan-depth 0`, and `--max-projects` refuses only the new context;
//! * the reported bytes distinguish physical unique payload
//!   (`sharedInputs.unique*`) from per-slot logical sizes
//!   (`contexts[].logicalInputBytes`), and unloading all contexts returns only
//!   the `externally_retained_*` counters to baseline (the cache may still own
//!   its evictable payload; no RSS threshold is asserted).
//!
//! These are protocol-level facts. No editor GUI or real device was run; that
//! acceptance belongs to.

#[path = "support/native.rs"]
pub mod native;

use native::*;

use std::path::{Path, PathBuf};

use lsp_server::{Message, Request, RequestId};
use serde_json::{Value, json};

/// The one module page `write_project` writes.
const PAGE_REL: &str = "entry/src/main/ets/pages/Index.ets";

fn write_source(root: &Path, text: &str) {
    let page = root.join(PAGE_REL);
    std::fs::create_dir_all(page.parent().unwrap()).unwrap();
    std::fs::write(page, text).unwrap();
}

/// A closed second source file. Queries parse it on demand; because it is not
/// open, the raw parse is content-keyed and therefore shareable across
/// worktrees that present the same bytes.
const UTIL_REL: &str = "entry/src/main/ets/pages/Util.ets";

fn write_util(root: &Path, text: &str) {
    let path = root.join(UTIL_REL);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn load_util(process: &mut NativeProcess, id: i32, root: &Path) {
    // The page imports `./Util`; pulling its diagnostics resolves the import
    // and parses the closed dependency. That parse is content-keyed, so a peer
    // worktree with the same bytes reuses it.
    let diagnostics = pull_diagnostics(process, id, &uri_in(root, PAGE_REL));
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic["severity"] != json!(1)),
        "the shared fixture has no error diagnostic: {diagnostics:?}"
    );
}

fn dir_uri(path: &Path) -> String {
    url::Url::from_directory_path(path.canonicalize().unwrap())
        .expect("a directory URI")
        .to_string()
}

fn status(process: &mut NativeProcess, id: i32) -> Value {
    request(process, id, "arkts/workspaceStatus", json!({}))
}

fn project_contexts(status: &Value) -> Vec<Value> {
    status["contexts"]
        .as_array()
        .expect("contexts")
        .iter()
        .filter(|context| context["mode"] == "project")
        .cloned()
        .collect()
}

fn context_root(context: &Value) -> &str {
    context["root"].as_str().expect("a context root")
}

fn same_path(text: &str, path: &Path) -> bool {
    let expected = arkts_lsp::text::normalize_path_spelling(
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf()),
    );
    let actual = arkts_lsp::text::normalize_path_spelling(PathBuf::from(text));
    actual == expected
}

fn context_for<'a>(contexts: &'a [Value], root: &Path) -> Option<&'a Value> {
    contexts
        .iter()
        .find(|context| same_path(context_root(context), root))
}

fn number(value: &Value, key: &str) -> usize {
    value[key]
        .as_u64()
        .unwrap_or_else(|| panic!("{key} is a non-negative integer in {value}")) as usize
}

/// Drive the stepped project build by asking for status until `expected`
/// projects exist and each reports `ready`. A status request advances the
/// build, so this is deterministic progress, not a wall-clock wait.
fn wait_ready(process: &mut NativeProcess, mut id: i32, expected: usize) -> (Value, i32) {
    for _ in 0..400 {
        let current = status(process, id);
        id += 1;
        let contexts = project_contexts(&current);
        if contexts.len() == expected && contexts.iter().all(|context| context["state"] == "ready")
        {
            return (current, id);
        }
    }
    panic!(
        "the session never reported {expected} ready project contexts; stderr so far:\n{}",
        process.stderr_text()
    );
}

/// Wait for the answer to `target`, sending status probes so a stepped build
/// (a reload owned by the build's terminal step) can finish without a sleep.
fn wait_for_answer(process: &mut NativeProcess, target: i32, mut probe: i32) -> Value {
    for _ in 0..400 {
        let probe_id = probe;
        probe += 1;
        process.send(Message::Request(Request::new(
            RequestId::from(probe_id),
            "arkts/workspaceStatus".to_owned(),
            json!({}),
        )));
        loop {
            match process.recv_message() {
                Message::Response(response) if response.id == RequestId::from(target) => {
                    return response
                        .response_result
                        .unwrap_or_else(|error| panic!("request {target} failed: {error:?}"));
                }
                Message::Response(response) if response.id == RequestId::from(probe_id) => break,
                _ => {}
            }
        }
    }
    panic!(
        "request {target} never answered; stderr so far:\n{}",
        process.stderr_text()
    );
}

fn execute(process: &mut NativeProcess, id: i32, command: &str, root: &Path) -> Value {
    request(
        process,
        id,
        "workspace/executeCommand",
        json!({
            "command": command,
            "arguments": [{ "uri": dir_uri(root) }],
        }),
    )
}

fn initialize(process: &mut NativeProcess, workspace_root: &Path) {
    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "workspaceFolders": [{ "uri": dir_uri(workspace_root), "name": "ws" }],
        "capabilities": {},
    }));
    assert!(
        response.response_result.is_ok(),
        "the workspace initializes: {response:?}"
    );
    process.initialized();
}

fn document_symbols(process: &mut NativeProcess, id: i32, uri: &str) -> Vec<Value> {
    let result = request(
        process,
        id,
        "textDocument/documentSymbol",
        json!({ "textDocument": { "uri": uri } }),
    );
    result
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("documentSymbol answers an array: {result}"))
}

fn symbol_names(symbols: &[Value]) -> Vec<&str> {
    symbols
        .iter()
        .filter_map(|symbol| symbol["name"].as_str())
        .collect()
}

/// A workspace root holding the named projects, each with `write_project`'s
/// minimal manifest tree and its own source text.
fn workspace_with_projects(name: &str, projects: &[(&str, &str)]) -> (NativeWorkspace, PathBuf) {
    let workspace = NativeWorkspace::new();
    let root = workspace.parent.join(name);
    std::fs::create_dir_all(&root).unwrap();
    for (project, source) in projects {
        let project_root = root.join(project);
        write_project(&project_root);
        write_source(&project_root, source);
    }
    (workspace, root)
}

/// One child PID hosts four project worktrees and answers for each of them.
///
/// The fake toolchain has no Node and no ace-server entry, so the broker
/// cannot run at all; a project answer therefore came from this process. The
/// PID is the harness's one child, reported instead of reading a platform
/// process table. The four roots are different physical paths on purpose.
#[test]
fn one_process_hosts_four_project_worktrees_without_a_per_project_server() {
    let (workspace, root) = workspace_with_projects(
        "four-projects",
        &[
            ("a", "export function onlyA(): number { return 1; }\n"),
            ("b", "export function onlyB(): number { return 2; }\n"),
            ("c", "export function onlyC(): number { return 3; }\n"),
            ("d", "export function onlyD(): number { return 4; }\n"),
        ],
    );
    let mut process = start_hapx(
        &root,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--verbose"],
        &[],
    );
    initialize(&mut process, &root);
    let (status, mut id) = wait_ready(&mut process, 2, 4);
    let contexts = project_contexts(&status);
    assert_eq!(
        contexts.len(),
        4,
        "one session keeps four contexts: {status}"
    );
    let mut roots: Vec<&str> = contexts.iter().map(context_root).collect();
    roots.sort_unstable();
    roots.dedup();
    assert_eq!(
        roots.len(),
        4,
        "the four contexts are different roots: {status}"
    );
    let sdk_roots: std::collections::BTreeSet<&str> = contexts
        .iter()
        .filter_map(|context| context["sdkRoot"].as_str())
        .collect();
    assert_eq!(
        sdk_roots.len(),
        1,
        "every project resolves the one registered SDK tree: {status}"
    );

    let pid = process.pid();
    assert_ne!(pid, 0, "the harness spawned one child process");
    for (index, project) in ["a", "b", "c", "d"].into_iter().enumerate() {
        let project_root = root.join(project);
        let source = [
            "export function onlyA(): number { return 1; }\n",
            "export function onlyB(): number { return 2; }\n",
            "export function onlyC(): number { return 3; }\n",
            "export function onlyD(): number { return 4; }\n",
        ][index];
        process.did_open(&uri_in(&project_root, PAGE_REL), source);
        let symbols = document_symbols(&mut process, id, &uri_in(&project_root, PAGE_REL));
        id += 1;
        let expected = format!("only{}", project.to_uppercase());
        assert!(
            symbol_names(&symbols).contains(&expected.as_str()),
            "project {project} answered from its own source in pid {pid}: {symbols:?}"
        );
    }
    assert!(
        process.stderr_text().contains("native arkts-lsp"),
        "the session reports the native backend: {}",
        process.stderr_text()
    );
    process.shutdown_and_exit(id);
}

/// Run one session over a workspace of `utils.len()` byte-identical projects
/// (one per entry, each with its own `Util.ets` text) and return the session's
/// `sharedInputs` after every project has answered a query that parses its
/// closed import.
///
/// All projects are discovered together at `initialize`, which is the session
/// stage where the shared cache is live across contexts. A project added later
/// by `didOpen` re-observes the workspace first, so staging 1→2→4 documents in
/// one session would clear the cache on each add; the 1/2/4 comparison instead
/// runs one session per count. Each session is still a single native process.
fn session_with_worktrees(name: &str, utils: &[&str]) -> (Value, Value) {
    let workspace = NativeWorkspace::new();
    let root = workspace.parent.join(name);
    std::fs::create_dir_all(&root).unwrap();
    let source = "import { sharedUtil } from './Util';\nexport const value = sharedUtil();\n";
    let projects: Vec<PathBuf> = (0..utils.len())
        .map(|index| root.join(format!("p{index}")))
        .collect();
    for (project, util) in projects.iter().zip(utils) {
        write_project(project);
        write_source(project, source);
        write_util(project, util);
    }
    let mut process = start_hapx(
        &root,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[],
    );
    initialize(&mut process, &root);
    let (loaded, mut id) = wait_ready(&mut process, 2, projects.len());
    assert_eq!(
        project_contexts(&loaded).len(),
        projects.len(),
        "every project is hosted by the one session: {loaded}"
    );
    for project in &projects {
        process.did_open(&uri_in(project, PAGE_REL), source);
        load_util(&mut process, id, project);
        id += 1;
    }
    // Barrier for the background declaration-index preparation:
    // `workspace/symbol` answers only after every project slot's catalog
    // generation is prepared, so the shared-input status below measures steady
    // state instead of racing the preparation.
    let symbols = request(&mut process, id, "workspace/symbol", json!({ "query": "" }));
    assert!(
        symbols.is_array(),
        "the multi-project symbol answer is a list: {symbols}"
    );
    id += 1;
    let (status, _) = wait_ready(&mut process, id, projects.len());
    (status["sharedInputs"].clone(), status)
}

/// Four byte-identical worktrees over one SDK share one text/parse generation:
/// `parses`, `contentEntries` and the unique payload do not grow from 1 to 2 to
/// 4 projects. Each distinct content is parsed once — the closed dependency and
/// the project source the declaration index reads — never once per worktree.
/// `reads` grows for each new **physical** path's first IO, which is an
/// auditable reason for a read and not a sharing failure.
#[test]
fn one_process_hosts_four_byte_identical_worktrees_with_one_parse_per_content() {
    let util = "export function sharedUtil(): number { return 7; }\n";
    let (one, _) = session_with_worktrees("identical-1", &[util]);
    let (two, _) = session_with_worktrees("identical-2", &[util, util]);
    let (four, four_status) = session_with_worktrees("identical-4", &[util, util, util, util]);

    for (label, stats) in [("2 projects", &two), ("4 projects", &four)] {
        for key in [
            "parses",
            "content_entries",
            "unique_text_bytes",
            "unique_parse_bytes",
        ] {
            assert_eq!(
                number(stats, key),
                number(&one, key),
                "`{key}` must not grow with the project count ({label}): 1 project {one}, {label} {stats}"
            );
        }
    }
    // Two distinct contents cross the shared cache in this fixture: the closed
    // dependency (parsed by the diagnostics query) and the project source the
    // background declaration-index preparation reads. The sharing rule is one
    // parse per content, not one parse per session; a per-worktree parse would
    // be eight executions for four worktrees.
    let parses = number(&four, "parses");
    assert!(
        parses <= 2,
        "four identical worktrees share one parse per distinct content: {four}"
    );
    assert!(
        parses < 4,
        "a per-project parse would be four executions: {four}"
    );
    assert!(
        number(&four, "reads") > number(&two, "reads")
            && number(&two, "reads") > number(&one, "reads"),
        "each new physical path is a first read (not a shared read): 1 {one}, 2 {two}, 4 {four}"
    );
    assert!(
        number(&four, "unique_text_bytes") > 0 && number(&four, "unique_parse_bytes") > 0,
        "the unique payload is observable: {four}"
    );

    // Logical sizes are per project slot and overlap: four identical projects
    // charge the same bytes four times. Summing them would fabricate physical
    // memory, so the test only asserts the relation against the physical field.
    let logical: usize = project_contexts(&four_status)
        .iter()
        .map(|context| number(context, "logicalInputBytes"))
        .sum();
    assert!(
        logical > number(&four, "unique_text_bytes"),
        "logicalInputBytes is an overlapping, per-slot measurement and must not be summed as a physical total: {four_status}"
    );
    for context in project_contexts(&four_status) {
        assert!(
            number(&context, "inputFiles") > 0,
            "a ready context publishes input files: {context}"
        );
    }
}

/// A worktree whose bytes differ adds exactly its own text and parse: one more
/// parse and one more content identity than five identical worktrees, not a
/// second copy of the shared four.
#[test]
fn a_worktree_with_different_bytes_adds_only_its_own_parse() {
    let util = "export function sharedUtil(): number { return 7; }\n";
    let different_util = "export function sharedUtil(): number {\n  return 9;\n}\n";
    let (identical, _) = session_with_worktrees("bytes-identical-5", &[util; 5]);
    let (variant, _) =
        session_with_worktrees("bytes-variant-5", &[util, util, util, util, different_util]);

    assert_eq!(
        number(&variant, "parses"),
        number(&identical, "parses") + 1,
        "only the different text is parsed: identical {identical}, variant {variant}"
    );
    assert_eq!(
        number(&variant, "content_entries"),
        number(&identical, "content_entries") + 1,
        "only the different text is a new content identity: identical {identical}, variant {variant}"
    );
    assert_eq!(
        number(&variant, "unique_text_bytes"),
        number(&identical, "unique_text_bytes") + different_util.len(),
        "the different text is added once while the shared text stays for the other four: identical {identical}, variant {variant}"
    );
    assert!(
        number(&variant, "unique_parse_bytes") > number(&identical, "unique_parse_bytes"),
        "the different parse adds payload once: identical {identical}, variant {variant}"
    );
    assert!(
        number(&variant, "parses") < 5,
        "five worktrees must not each parse their own copy: {variant}"
    );
}

/// Two toolchains selected by per-project `.hapx/config.toml` keep two SDK
/// models and two contexts; neither shadows the other.
#[test]
fn different_sdk_versions_keep_two_models_and_two_contexts() {
    let (workspace, root) = workspace_with_projects(
        "two-sdks",
        &[
            ("a", "export function fromA(): number { return 1; }\n"),
            ("b", "export function fromB(): number { return 2; }\n"),
        ],
    );
    write_toolchain_named(&workspace.data_dir, "api-7.0-ide-1.0");
    std::fs::write(
        workspace
            .data_dir
            .join("toolchains/api-7.0-ide-1.0/ide/sdk/default/sdk-pkg.json"),
        r#"{ "data": { "version": "7.0", "apiVersion": "7.0", "platformVersion": "7.0.0" } }"#,
    )
    .unwrap();
    for (project, toolchain) in [("a", "api-6.0-ide-1.0"), ("b", "api-7.0-ide-1.0")] {
        let config = root.join(project).join(".hapx/config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(config, format!("toolchain = '{toolchain}'\n")).unwrap();
    }
    let mut process = start_hapx_with_project_selection(
        &root,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[],
    );
    initialize(&mut process, &root);
    let (status, id) = wait_ready(&mut process, 2, 2);
    let contexts = project_contexts(&status);
    let a = context_for(&contexts, &root.join("a")).expect("context A");
    let b = context_for(&contexts, &root.join("b")).expect("context B");
    assert_ne!(
        a["sdkRoot"], b["sdkRoot"],
        "each project resolved its own toolchain SDK: {status}"
    );
    assert_ne!(
        a["configurationGeneration"], b["configurationGeneration"],
        "the contexts carry different configuration identities: {status}"
    );
    let sdk = &status["sharedSdk"];
    assert!(
        number(sdk, "live_models") >= 2,
        "two different SDK trees keep two live models: {sdk}"
    );
    assert!(
        number(sdk, "loads") >= 2,
        "each distinct SDK root is loaded at least once: {sdk}"
    );
    process.shutdown_and_exit(id);
}

/// The complete session: load two projects, send two queries without reading,
/// unload A, keep serving B and A's unsaved overlay, reload A, unload all, then
/// shut down cleanly (exit 0).
#[test]
fn one_session_loads_queries_unloads_resumes_and_shuts_down_cleanly() {
    let (workspace, root) = workspace_with_projects(
        "lifecycle",
        &[
            ("a", "export function onlyA(): number { return 1; }\n"),
            ("b", "export function onlyB(): number { return 2; }\n"),
        ],
    );
    let a_root = root.join("a");
    let b_root = root.join("b");
    let mut process = start_hapx(
        &root,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--verbose"],
        &[],
    );
    initialize(&mut process, &root);
    let (loaded, _) = wait_ready(&mut process, 2, 2);
    assert_eq!(project_contexts(&loaded).len(), 2, "{loaded}");
    process.did_open(
        &uri_in(&a_root, PAGE_REL),
        "export function onlyA(): number { return 1; }\n",
    );
    process.did_open(
        &uri_in(&b_root, PAGE_REL),
        "export function onlyB(): number { return 2; }\n",
    );
    let mut id = 12;
    let pid = process.pid();

    // Two queries in flight: send both before reading either answer.
    process.send(Message::Request(Request::new(
        RequestId::from(10),
        "textDocument/documentSymbol".to_owned(),
        json!({ "textDocument": { "uri": uri_in(&a_root, PAGE_REL) } }),
    )));
    process.send(Message::Request(Request::new(
        RequestId::from(11),
        "textDocument/documentSymbol".to_owned(),
        json!({ "textDocument": { "uri": uri_in(&b_root, PAGE_REL) } }),
    )));
    let answers = process.collect_responses(&[10, 11]);
    for (id, expected) in [(10, "onlyA"), (11, "onlyB")] {
        let symbols = answers
            .iter()
            .find(|answer| answer.id == RequestId::from(id))
            .and_then(|answer| answer.response_result.as_ref().ok())
            .unwrap_or_else(|| panic!("the concurrent query {id} answers"));
        assert!(
            symbols
                .as_array()
                .is_some_and(|symbols| symbol_names(symbols).contains(&expected)),
            "response for {expected}: {symbols}"
        );
    }
    // An unsaved overlay on A must survive the unload.
    let unsaved = "export function unsavedOnly(): number { return 3; }\n";
    did_change(&mut process, &uri_in(&a_root, PAGE_REL), 2, unsaved);

    let report = execute(&mut process, id, "arkts.unloadProject", &a_root);
    id += 1;
    assert_eq!(report["releasedContexts"], json!(1), "{report}");
    assert!(
        report["remainingContexts"].as_u64().unwrap_or(0) >= 1,
        "B is still attached: {report}"
    );

    let after_unload = status(&mut process, id);
    id += 1;
    let contexts = project_contexts(&after_unload);
    assert!(
        context_for(&contexts, &a_root).is_none(),
        "A's context is gone: {after_unload}"
    );
    assert!(
        context_for(&contexts, &b_root).is_some(),
        "B is unaffected: {after_unload}"
    );
    assert!(
        after_unload["pausedProjects"]
            .as_array()
            .is_some_and(|paused| {
                paused.iter().any(|entry| {
                    entry["root"]
                        .as_str()
                        .is_some_and(|text| same_path(text, &a_root))
                })
            }),
        "A is paused, not forgotten: {after_unload}"
    );

    let b_symbols = document_symbols(&mut process, id, &uri_in(&b_root, PAGE_REL));
    id += 1;
    assert!(
        symbol_names(&b_symbols).contains(&"onlyB"),
        "B keeps answering in pid {pid}: {b_symbols:?}"
    );

    // The unloaded root is served as the detached file service, so its open
    // overlay still answers with the unsaved text.
    let a_detached = document_symbols(&mut process, id, &uri_in(&a_root, PAGE_REL));
    id += 1;
    assert!(
        symbol_names(&a_detached).contains(&"unsavedOnly"),
        "the unsaved overlay survives the unload: {a_detached:?}"
    );

    // Reload A; its answer is owned by the build's terminal step, so advance
    // the build with status probes rather than sleeping.
    process.send(Message::Request(Request::new(
        RequestId::from(id),
        "workspace/executeCommand".to_owned(),
        json!({
            "command": "arkts.reloadProject",
            "arguments": [{ "uri": dir_uri(&a_root) }],
        }),
    )));
    let reload_id = id;
    id += 1;
    let _ = wait_for_answer(&mut process, reload_id, id);
    let (reloaded, next) = wait_ready(&mut process, id, 2);
    id = next;
    assert!(
        context_for(&project_contexts(&reloaded), &a_root).is_some(),
        "A is attached again: {reloaded}"
    );
    let a_after_reload = document_symbols(&mut process, id, &uri_in(&a_root, PAGE_REL));
    id += 1;
    assert!(
        symbol_names(&a_after_reload).contains(&"unsavedOnly"),
        "the overlay still belongs to A after the reload: {a_after_reload:?}"
    );

    for project in [&a_root, &b_root] {
        let report = execute(&mut process, id, "arkts.unloadProject", project);
        id += 1;
        assert_eq!(report["releasedContexts"], json!(1), "{report}");
    }
    let all_unloaded = status(&mut process, id);
    id += 1;
    assert!(
        project_contexts(&all_unloaded).is_empty(),
        "no project context remains: {all_unloaded}"
    );
    assert_eq!(
        all_unloaded["pausedProjects"].as_array().map(Vec::len),
        Some(2),
        "both roots are paused until shutdown: {all_unloaded}"
    );
    process.shutdown_and_exit(id);
}

/// An unload of A does not break a query for B that is already in flight.
#[test]
fn concurrent_queries_survive_an_unload_of_the_other_project() {
    let (workspace, root) = workspace_with_projects(
        "concurrent-unload",
        &[
            ("a", "export function onlyA(): number { return 1; }\n"),
            ("b", "export function onlyB(): number { return 2; }\n"),
        ],
    );
    let a_root = root.join("a");
    let b_root = root.join("b");
    let mut process = start_hapx(
        &root,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[],
    );
    initialize(&mut process, &root);
    let (_, mut id) = wait_ready(&mut process, 2, 2);
    process.did_open(
        &uri_in(&b_root, PAGE_REL),
        "export function onlyB(): number { return 2; }\n",
    );

    process.send(Message::Request(Request::new(
        RequestId::from(10),
        "workspace/executeCommand".to_owned(),
        json!({
            "command": "arkts.unloadProject",
            "arguments": [{ "uri": dir_uri(&a_root) }],
        }),
    )));
    process.send(Message::Request(Request::new(
        RequestId::from(11),
        "textDocument/documentSymbol".to_owned(),
        json!({ "textDocument": { "uri": uri_in(&b_root, PAGE_REL) } }),
    )));
    let answers = process.collect_responses(&[10, 11]);
    let report = answers
        .iter()
        .find(|answer| answer.id == RequestId::from(10))
        .and_then(|answer| answer.response_result.as_ref().ok())
        .expect("the unload answers");
    assert_eq!(report["releasedContexts"], json!(1), "{report}");
    let symbols = answers
        .iter()
        .find(|answer| answer.id == RequestId::from(11))
        .and_then(|answer| answer.response_result.as_ref().ok())
        .expect("the concurrent B query answers");
    assert!(
        symbols
            .as_array()
            .is_some_and(|symbols| symbol_names(symbols).contains(&"onlyB")),
        "B answered while A unloaded: {symbols}"
    );

    let current = status(&mut process, id);
    id += 1;
    assert!(
        context_for(&project_contexts(&current), &b_root).is_some(),
        "B is still a project context: {current}"
    );
    process.shutdown_and_exit(id);
}

/// Unloading every project leaves a detached file service that does not
/// silently reload a paused root until shutdown.
#[test]
fn unloading_all_projects_leaves_the_session_detached_until_shutdown() {
    let (workspace, root) = workspace_with_projects(
        "detached-after-unload",
        &[
            ("a", "export function onlyA(): number { return 1; }\n"),
            ("b", "export function onlyB(): number { return 2; }\n"),
        ],
    );
    let a_root = root.join("a");
    let b_root = root.join("b");
    let mut process = start_hapx(
        &root,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[],
    );
    initialize(&mut process, &root);
    let (_, mut id) = wait_ready(&mut process, 2, 2);
    for project in [&a_root, &b_root] {
        let report = execute(&mut process, id, "arkts.unloadProject", project);
        id += 1;
        assert_eq!(report["releasedContexts"], json!(1), "{report}");
    }
    let detached = status(&mut process, id);
    id += 1;
    assert!(
        project_contexts(&detached).is_empty(),
        "no project context remains: {detached}"
    );
    assert_eq!(
        detached["pausedProjects"].as_array().map(Vec::len),
        Some(2),
        "{detached}"
    );

    // A new didOpen under a paused root is served detached, never reloaded.
    let other = b_root.join("entry/src/main/ets/other.ets");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&other, "export const other = 1;\n").unwrap();
    process.did_open(
        &uri_in(&b_root, "entry/src/main/ets/other.ets"),
        "export const other = 1;\n",
    );
    let still_detached = status(&mut process, id);
    id += 1;
    assert!(
        project_contexts(&still_detached).is_empty(),
        "a paused root is not resurrected by a document: {still_detached}"
    );
    process.shutdown_and_exit(id);
}

/// A project twenty parent directories below the workspace is found by
/// `didOpen` under `--scan-depth 0` and routes to its own context.
#[test]
fn a_project_twenty_levels_below_the_workspace_routes_to_its_own_context() {
    let workspace = NativeWorkspace::new();
    let root = workspace.parent.join("deep-workspace");
    let mut project = root.clone();
    for level in 0..20 {
        project = project.join(format!("level{level:02}"));
    }
    let project = project.join("deep-app");
    write_project(&project);
    let source = "export function fromTwentyLevels(): number { return 20; }\n";
    write_source(&project, source);

    let mut process = start_hapx(
        &root,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--scan-depth", "0"],
        &[],
    );
    initialize(&mut process, &root);
    let (initial, mut id) = wait_ready(&mut process, 2, 0);
    assert!(project_contexts(&initial).is_empty(), "{initial}");

    process.did_open(&uri_in(&project, PAGE_REL), source);
    let (loaded, next) = wait_ready(&mut process, id, 1);
    id = next;
    let contexts = project_contexts(&loaded);
    let context = context_for(&contexts, &project)
        .unwrap_or_else(|| panic!("the deep project has its own context: {loaded}"));
    assert!(
        number(context, "inputFiles") > 0,
        "the deep context preloaded its inputs: {context}"
    );
    assert!(
        number(context, "logicalInputBytes") > 0,
        "the deep context reports its logical input size: {context}"
    );
    process.shutdown_and_exit(id);
}

/// `--max-projects` refuses only a *new* context: the loaded project keeps
/// serving, the refused root is served detached, and unloading the loaded
/// project frees the slot for the refused one.
#[test]
fn the_automatic_project_budget_refuses_only_the_new_context() {
    let (workspace, root) = workspace_with_projects(
        "project-budget",
        &[
            ("a", "export function onlyA(): number { return 1; }\n"),
            ("b", "export function onlyB(): number { return 2; }\n"),
        ],
    );
    let a_root = root.join("a");
    let b_root = root.join("b");
    let mut process = start_hapx(
        &root,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &[
            "--experimental",
            "--verbose",
            "--scan-depth",
            "0",
            "--max-projects",
            "1",
        ],
        &[],
    );
    initialize(&mut process, &root);
    let (initial, mut id) = wait_ready(&mut process, 2, 0);
    assert!(project_contexts(&initial).is_empty(), "{initial}");

    process.did_open(
        &uri_in(&a_root, PAGE_REL),
        "export function onlyA(): number { return 1; }\n",
    );
    let (one, next) = wait_ready(&mut process, id, 1);
    id = next;
    assert!(
        context_for(&project_contexts(&one), &a_root).is_some(),
        "the first automatic context fits the budget: {one}"
    );

    process.did_open(
        &uri_in(&b_root, PAGE_REL),
        "export function onlyB(): number { return 2; }\n",
    );
    // The refusal is the session's bounded-coverage notice, delivered as a
    // `window/logMessage` (the client-visible trace channel).
    let notice = process.expect_log_message_containing("exceeds automatic context limit");
    assert!(
        notice.contains(
            &arkts_lsp::text::normalize_path_spelling(b_root.canonicalize().unwrap())
                .display()
                .to_string()
        ),
        "the refusal names the root: {notice}"
    );
    let refused = status(&mut process, id);
    id += 1;
    let contexts = project_contexts(&refused);
    assert_eq!(
        contexts.len(),
        1,
        "the budget refuses the second context: {refused}"
    );
    assert!(
        context_for(&contexts, &a_root).is_some(),
        "the loaded project is unaffected: {refused}"
    );
    let a_symbols = document_symbols(&mut process, id, &uri_in(&a_root, PAGE_REL));
    id += 1;
    assert!(
        symbol_names(&a_symbols).contains(&"onlyA"),
        "A still answers after the refusal: {a_symbols:?}"
    );

    let report = execute(&mut process, id, "arkts.unloadProject", &a_root);
    id += 1;
    assert_eq!(report["releasedContexts"], json!(1), "{report}");
    process.did_open(
        &uri_in(&b_root, PAGE_REL),
        "export function onlyB(): number { return 2; }\n",
    );
    let (freed, next) = wait_ready(&mut process, id, 1);
    id = next;
    assert!(
        context_for(&project_contexts(&freed), &b_root).is_some(),
        "the freed slot admits the rejected project: {freed}"
    );
    process.shutdown_and_exit(id);
}

/// The reported bytes keep the three categories apart, and the only
/// process-level reclamation assertion is that no external pin remains after
/// every project unloads. The shared cache may still own evictable payload;
/// that is not a leak and is not asserted as RSS.
#[test]
fn unique_logical_and_retained_bytes_are_reported_separately() {
    let source = "import { sharedUtil } from './Util';\nexport const value = sharedUtil();\n";
    let util = "export function sharedUtil(): number { return 7; }\n";
    let (workspace, root) = workspace_with_projects(
        "byte-accounting",
        &[("a", source), ("b", source), ("c", source), ("d", source)],
    );
    for project in ["a", "b", "c", "d"] {
        write_util(&root.join(project), util);
    }
    let mut process = start_hapx(
        &root,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[],
    );
    initialize(&mut process, &root);
    let (_, mut id) = wait_ready(&mut process, 2, 4);
    for project in ["a", "b", "c", "d"] {
        let project_root = root.join(project);
        process.did_open(&uri_in(&project_root, PAGE_REL), source);
        load_util(&mut process, id, &project_root);
        id += 1;
    }
    let (loaded, next) = wait_ready(&mut process, id, 4);
    id = next;
    let inputs = &loaded["sharedInputs"];
    for key in [
        "unique_text_bytes",
        "unique_parse_bytes",
        "externally_retained_text_bytes",
        "externally_retained_parse_bytes",
    ] {
        assert!(
            inputs.get(key).is_some(),
            "`{key}` is part of the session's accounting surface: {inputs}"
        );
    }
    assert!(number(inputs, "unique_text_bytes") > 0, "{inputs}");
    assert!(number(inputs, "unique_parse_bytes") > 0, "{inputs}");
    assert!(
        process.pid() != 0,
        "the reported unique child PID is non-zero"
    );

    // Closing the overlays first leaves the detached service with no document:
    // then every external pin belongs to a project context and must drop with
    // the last unload. An open overlay is itself a real consumer and is not
    // claimed to be reclaimed here.
    for project in ["a", "b", "c", "d"] {
        process.did_close(&uri_in(&root.join(project), PAGE_REL));
    }
    let (_, next) = wait_ready(&mut process, id, 4);
    id = next;

    for project in ["a", "b", "c", "d"] {
        let report = execute(&mut process, id, "arkts.unloadProject", &root.join(project));
        id += 1;
        assert_eq!(report["releasedContexts"], json!(1), "{report}");
    }
    let after = status(&mut process, id);
    id += 1;
    let inputs = &after["sharedInputs"];
    assert!(
        project_contexts(&after).is_empty(),
        "every project context is gone after the unloads: {after}"
    );
    assert_eq!(
        number(inputs, "externally_retained_text_bytes"),
        0,
        "no project or snapshot pin keeps text after the unloads: {after}"
    );
    assert_eq!(
        number(inputs, "externally_retained_parse_bytes"),
        0,
        "no project or snapshot pin keeps a parse after the unloads: {after}"
    );
    process.shutdown_and_exit(id);
}

/// `on-demand` does no initial downward scan but file-driven discovery still
/// loads each project; `explicit` serves exactly the named projects and never
/// scans a sibling into the session.
#[test]
fn on_demand_and_explicit_modes_select_their_expected_contexts() {
    let (workspace, root) = workspace_with_projects(
        "discovery-modes",
        &[
            ("a", "export function onlyA(): number { return 1; }\n"),
            ("b", "export function onlyB(): number { return 2; }\n"),
            ("c", "export function onlyC(): number { return 3; }\n"),
        ],
    );

    let mut on_demand = start_hapx(
        &root,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--discovery", "on-demand"],
        &[],
    );
    initialize(&mut on_demand, &root);
    let (initial, mut id) = wait_ready(&mut on_demand, 2, 0);
    assert!(
        project_contexts(&initial).is_empty(),
        "on-demand performs no initial downward scan: {initial}"
    );
    for (index, project) in ["a", "b"].into_iter().enumerate() {
        let project_root = root.join(project);
        on_demand.did_open(
            &uri_in(&project_root, PAGE_REL),
            "export const opened = 1;\n",
        );
        let (current, next) = wait_ready(&mut on_demand, id, index + 1);
        id = next;
        assert!(
            context_for(&project_contexts(&current), &project_root).is_some(),
            "{project} loads by file-driven discovery in on-demand mode: {current}"
        );
    }
    on_demand.shutdown_and_exit(id);

    let a_root = root.join("a");
    let b_root = root.join("b");
    let mut explicit = start_hapx(
        &root,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--discovery", "explicit"],
        &[&a_root, &b_root],
    );
    initialize(&mut explicit, &root);
    let (loaded, id) = wait_ready(&mut explicit, 2, 2);
    let contexts = project_contexts(&loaded);
    assert!(
        context_for(&contexts, &a_root).is_some() && context_for(&contexts, &b_root).is_some(),
        "the explicit roots are served: {loaded}"
    );
    assert!(
        context_for(&contexts, &root.join("c")).is_none(),
        "explicit mode never scans a sibling project: {loaded}"
    );
    explicit.shutdown_and_exit(id);
}
