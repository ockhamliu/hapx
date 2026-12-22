// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Mixed ArkTS projects through the CLI, stdio and the Zed extension.
//!
//! The project fixture routes one `entry` module to static ETS
//! (`arkTSVersion: "1.2"`) and one `shared` module to ordinary ArkTS 1.1, with
//! a `.ts` barrel and `.d.ts` declaration beside them. The tests assert the
//! observable behavior of the real `hapx` binary:
//!
//! * `hapx check` routes every module by the project declaration, by
//!   `--lang arkts` and by `--lang ets-static`, and keeps `.ts`/`.d.ts` on
//!   their own grammar;
//! * a missing toolchain still produces the static diagnostics the run can
//!   prove, while reporting the result as incomplete;
//! * `hapx code` resolves a static package member, completes through a
//!   `.ts` barrel into a `.d.ts`, and each explicit grammar selection answers
//!   for that mode; the one-shot command writes no persistent cache;
//! * a real stdio session answers diagnostics, definition, hover and
//!   completion; a configuration notification leaves the grammar fixed, a
//!   watched `build-profile.json5` edit applies it live, and a restarted
//!   process applies a new explicit grammar;
//! * `initializationOptions.hapx.languageMode` is the wire equivalent and the
//!   command line wins when both name a grammar;
//! * the opt-in persistent surface index writes a generation below the project
//!   cache, warm-loads it within one grammar, and keys it by the grammar so the
//!   other mode never reuses the generation;
//! * the argument list documented for Zed's `lsp.hapx.binary.arguments` starts
//!   the documented static session.
//!
//! A live Zed UI is not exercised here. The extension configuration is covered
//! by `zed_extension_config.rs` (manifest and documentation) and by the
//! extension's own `plan_launch` tests; the process-level claim here is the
//! documented argv over the stdio wire. Expectations are HAPX's local,
//! hermetic outputs.

#[path = "support/native.rs"]
pub mod native;

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

use lsp_server::{Message, Notification};
use serde_json::{Value, json};

const PAGE: &str = "entry/src/main/ets/Page.ets";
const PACKAGE_A: &str = "entry/src/main/ets/pkg/a.ets";
const PACKAGE_B: &str = "entry/src/main/ets/pkg/b.ets";
const MODEL: &str = "entry/src/main/ets/model.ts";
const BARREL: &str = "entry/src/main/ets/barrel.ts";
const TYPES: &str = "entry/src/main/ets/types.d.ts";
const LEGACY: &str = "shared/src/main/ets/Legacy.ets";

const STATIC_ASSIGNMENT: i64 = 2318;
const ORDINARY_CHAR_SYNTAX: i64 = 1005;
/// The decorator rule's code depends on the API gate the run can build; all
/// three are the same ordinary-ArkTS struct diagnostic at different SDK
/// coverage levels, and any one proves the module did not move to static ETS.
const ORDINARY_STRUCT_DECORATORS: [i64; 3] = [7003, 7011, 7014];

const SDK_IDENTITY: &str = r#"{"data":{"version":"6.0.0.1","apiVersion":"6.0","displayName":"Hermetic","platformVersion":"6.0.0"}}"#;

/// This target starts several real servers, each of which preloads a project
/// and builds an SDK model. Running all of them at once delays startup past the
/// harness's failure detector on a loaded machine, so the process tests take
/// this lock; `cargo test -- --test-threads=1` is not required to keep them
/// deterministic.
static SESSION_LOCK: Mutex<()> = Mutex::new(());

fn session_guard() -> MutexGuard<'static, ()> {
    SESSION_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One hermetic mixed project and all the directories a process session owns.
struct MixedProject {
    _temp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    state: PathBuf,
    sdk: PathBuf,
}

impl MixedProject {
    fn new() -> MixedProject {
        let temp = tempfile::tempdir().expect("a fixture tempdir");
        let parent = temp
            .path()
            .canonicalize()
            .expect("the tempdir is canonical");
        let root = parent.join("project");
        copy_tree(&fixture_project(), &root);
        let home = parent.join("home");
        let data = parent.join("data");
        let cache = parent.join("cache");
        let state = parent.join("state");
        let sdk = parent.join("sdk");
        for directory in [&home, &data, &cache, &state] {
            fs::create_dir_all(directory).expect("a session directory");
        }
        write_sdk(&sdk);
        MixedProject {
            _temp: temp,
            root,
            home,
            data,
            cache,
            state,
            sdk,
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn root_uri(&self) -> String {
        native::uri_in(&self.root, ".")
    }

    fn uri(&self, relative: &str) -> String {
        native::uri_in(&self.root, relative)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
        command
            .arg("--color")
            .arg("never")
            .current_dir(&self.root)
            .env("HOME", &self.home)
            .env("HAPX_HOME", &self.home)
            .env("HAPX_DATA_DIR", &self.data)
            .env("HAPX_CACHE_DIR", &self.cache)
            .env("HAPX_STATE_DIR", &self.state)
            .env("HAPX_TEST_DISABLE_TOOLCHAIN_DISCOVERY", "1")
            .env_remove("HAPX_TOOLCHAIN")
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_RUNTIME_DIR")
            .env_remove("HAPX_DEVECO_ROOT")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("XDG_STATE_HOME");
        command
    }

    fn run<I, S>(&self, arguments: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command()
            .args(arguments)
            .output()
            .expect("hapx starts")
    }

    /// One `hapx check` document. `sdk` chooses whether the run names the
    /// hermetic SDK root or is left to toolchain discovery (which finds none in
    /// this fixture).
    fn check(&self, language: Option<&str>, sdk: bool) -> (i32, Value) {
        let mut arguments = Vec::new();
        if let Some(language) = language {
            arguments.extend(["--lang", language]);
        }
        arguments.extend(["check", "--json"]);
        let root = self.root.to_string_lossy().into_owned();
        let sdk_root = self.sdk.to_string_lossy().into_owned();
        arguments.extend(["-C", root.as_str()]);
        if sdk {
            arguments.extend(["--sdk-root", sdk_root.as_str()]);
        }
        let output = self.run(arguments);
        (
            output.status.code().expect("an exit status"),
            parse_json(&output),
        )
    }

    /// Register a toolchain whose installation has no SDK, so `check` takes the
    /// missing-SDK path without consulting automatic host discovery.
    fn register_missing_toolchain(&self) {
        native::write_controlled_missing_registration(&self.data);
    }

    fn code(&self, queries: &[&str], language: Option<&str>) -> (i32, Value) {
        let mut arguments = Vec::new();
        if let Some(language) = language {
            arguments.extend(["--lang", language]);
        }
        arguments.extend(["code"]);
        arguments.extend(queries);
        arguments.extend(["--experimental", "--json"]);
        let sdk = self.sdk.to_string_lossy().into_owned();
        arguments.extend(["--sdk-root", sdk.as_str()]);
        let output = self.run(arguments);
        (
            output.status.code().expect("an exit status"),
            parse_json(&output),
        )
    }

    fn definition(&self, language: Option<&str>) -> (i32, Value) {
        let file = self.path(PACKAGE_B).to_string_lossy().into_owned();
        self.code(&["definition", file.as_str(), "--at", "3:13"], language)
    }

    fn start(&self, extra_args: &[&str]) -> native::NativeProcess {
        let mut arguments = vec!["--experimental"];
        arguments.extend(
            extra_args
                .iter()
                .copied()
                .filter(|argument| *argument != "--experimental"),
        );
        let projects = [self.root.as_path()];
        native::start_hapx_in_home(
            &self.home,
            &self.root,
            &self.data,
            &self.cache,
            &self.state,
            &arguments,
            &projects,
        )
    }

    fn initialize(&self, process: &mut native::NativeProcess) {
        self.initialize_with_options(process, Value::Null);
    }

    fn initialize_with_options(&self, process: &mut native::NativeProcess, options: Value) {
        let mut params = json!({
            "capabilities": {
                "workspace": {
                    "didChangeWatchedFiles": { "dynamicRegistration": true }
                }
            },
            "workspaceFolders": [{ "uri": self.root_uri(), "name": "mixed" }]
        });
        if !options.is_null() {
            params["initializationOptions"] = options;
        }
        let response = process.initialize(params);
        assert!(
            response.response_result.is_ok(),
            "the mixed project initializes without a registered toolchain: {:?}",
            response.response_result
        );
        process.initialized();
    }

    fn open(&self, process: &mut native::NativeProcess, relative: &str, language_id: &str) {
        let text = fs::read_to_string(self.path(relative)).expect("the fixture source");
        process.did_open_as(&self.uri(relative), language_id, &text);
    }

    fn diagnostics(
        &self,
        process: &mut native::NativeProcess,
        id: i32,
        relative: &str,
    ) -> Vec<i64> {
        codes_owned(&native::pull_diagnostics(process, id, &self.uri(relative)))
    }

    /// Page diagnostics plus the number of static package definitions in one
    /// fresh session, for the restart grammar matrix.
    fn session_probe(&self, language: &str) -> (Vec<i64>, usize) {
        let mut process = self.start(&["--lang", language]);
        self.initialize(&mut process);
        self.open(&mut process, PAGE, "ets");
        self.open(&mut process, PACKAGE_B, "ets");
        let page = self.diagnostics(&mut process, 2, PAGE);
        let definition = definition_locations(&native::request(
            &mut process,
            3,
            "textDocument/definition",
            json!({
                "textDocument": { "uri": self.uri(PACKAGE_B) },
                "position": { "line": 2, "character": 14 }
            }),
        ));
        process.shutdown_and_exit(9);
        (page, definition.len())
    }

    /// Run one session over the real persistent surface index and return the
    /// published generation plus the observation statistics the server reports.
    fn persistent_index_probe(&self, language: &str) -> PersistentIndexProbe {
        let mut process = self.start(&["--persistent-index", "--lang", language]);
        self.initialize(&mut process);
        self.open(&mut process, PAGE, "ets");
        let page = self.diagnostics(&mut process, 2, PAGE);

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut id = 100;
        let index = loop {
            let stats = native::request(
                &mut process,
                id,
                "arkts/runtimeStats",
                json!({ "level": "detailed" }),
            );
            let index = stats["index"].clone();
            if index["files"]["value"]
                .as_u64()
                .is_some_and(|files| files > 0)
            {
                break index;
            }
            assert!(
                Instant::now() < deadline,
                "the persistent index did not publish within 30s: {index}"
            );
            id += 1;
            std::thread::sleep(Duration::from_millis(20));
        };
        process.shutdown_and_exit(9);

        let generations = generation_directories(&self.cache);
        assert_eq!(
            generations.len(),
            1,
            "the store holds one published generation: {generations:?}"
        );
        let generation = generations[0].clone();
        PersistentIndexProbe {
            page,
            index,
            name: generation
                .file_name()
                .expect("a generation directory has a name")
                .to_string_lossy()
                .into_owned(),
            files: file_count(&generation),
            manifest: generation.join("manifest.bin").is_file(),
            shards: shard_file_count(&generation),
        }
    }

    fn replace_build_profile_version(&self, from: &str, to: &str) {
        let path = self.path("build-profile.json5");
        let text = fs::read_to_string(&path).expect("the build profile");
        assert!(
            text.contains(from),
            "the fixture build profile declares {from}"
        );
        fs::write(&path, text.replace(from, to)).expect("the build profile update");
    }
}

/// One `--persistent-index` session's durable result.
struct PersistentIndexProbe {
    page: Vec<i64>,
    /// The `index` object of `arkts/runtimeStats` at the detailed level.
    index: Value,
    /// The published generation directory's name below `surface-index`.
    name: String,
    /// Files written inside the generation directory.
    files: usize,
    /// Whether the generation's manifest is on disk.
    manifest: bool,
    /// `shard-*.bin` files written inside the generation directory.
    shards: usize,
}

impl PersistentIndexProbe {
    fn stat(&self, name: &str) -> u64 {
        self.index[name]["value"]
            .as_u64()
            .unwrap_or_else(|| panic!("the persistent index reports `{name}`: {}", self.index))
    }
}

fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/static_ets_mixed/project")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the repository root")
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("the destination directory");
    for entry in fs::read_dir(from).expect("the fixture directory") {
        let entry = entry.expect("a fixture entry");
        let destination = to.join(entry.file_name());
        if entry.file_type().expect("the entry type").is_dir() {
            copy_tree(&entry.path(), &destination);
        } else {
            fs::copy(entry.path(), destination).expect("a fixture file");
        }
    }
}

fn write_sdk(sdk: &Path) {
    for area in ["openharmony/ets/api", "openharmony/ets/component"] {
        fs::create_dir_all(sdk.join(area)).expect("an SDK area");
    }
    fs::create_dir_all(sdk.join("openharmony/ets/api/global")).expect("the SDK global area");
    fs::write(sdk.join("sdk-pkg.json"), SDK_IDENTITY).expect("the SDK identity");
    fs::write(
        sdk.join("openharmony/ets/api/@ohos.fixture.d.ts"),
        "declare const example: number;\n",
    )
    .expect("an SDK API declaration");
    fs::write(
        sdk.join("openharmony/ets/component/fixture.d.ts"),
        "declare const FixtureComponent: number;\n",
    )
    .expect("an SDK component declaration");
    fs::write(
        sdk.join("openharmony/ets/api/global/fixture.d.ts"),
        "declare const fixtureGlobal: number;\n",
    )
    .expect("an SDK global declaration");
}

/// A syntactically valid DevEco bundle below the isolated home. Automatic
/// discovery would select it if the hermetic switch did not disable the host
/// scan.
fn write_fake_deveco_bundle(home: &Path) {
    let contents = home.join("Applications/DevEco Studio.app/Contents");
    fs::create_dir_all(contents.join("Resources")).expect("a fake bundle Resources");
    fs::create_dir_all(contents.join("sdk/default")).expect("a fake bundle SDK");
    fs::write(
        contents.join("Info.plist"),
        "<key>CFBundleName</key><string>DevEco Studio</string>\n",
    )
    .expect("a fake bundle identity");
    fs::write(
        contents.join("Resources/product-info.json"),
        "{\"version\":\"1.0\"}\n",
    )
    .expect("a fake bundle version");
    fs::write(contents.join("sdk/default/sdk-pkg.json"), SDK_IDENTITY)
        .expect("a fake bundle SDK identity");
}

fn generation_directories(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries {
            let entry = entry.expect("a cache entry");
            if !entry.file_type().expect("the entry type").is_dir() {
                continue;
            }
            if entry.file_name().to_string_lossy().starts_with("gen-") {
                found.push(entry.path());
            } else {
                pending.push(entry.path());
            }
        }
    }
    found.sort();
    found
}

fn file_count(root: &Path) -> usize {
    let mut count = 0;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(directory).expect("a cache directory");
        for entry in entries {
            let entry = entry.expect("a cache entry");
            if entry.file_type().expect("the entry type").is_dir() {
                pending.push(entry.path());
            } else {
                count += 1;
            }
        }
    }
    count
}

fn shard_file_count(root: &Path) -> usize {
    fs::read_dir(root)
        .expect("a generation directory")
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_file())
                && entry.file_name().to_string_lossy().starts_with("shard-")
        })
        .count()
}

fn parse_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not JSON ({error}):\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn arkts_diagnostics<'a>(document: &'a Value, relative: &str) -> Vec<&'a Value> {
    document["diagnostics"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|diagnostic| diagnostic["source"] == "arkts")
        .filter(|diagnostic| {
            diagnostic["path"]
                .as_str()
                .is_some_and(|path| ends_with_relative(path, relative))
        })
        .collect()
}

/// A document identity from a diagnostic or query, compared with the
/// fixture-relative spelling on every platform.
fn ends_with_relative(path: &str, relative: &str) -> bool {
    path.replace('\\', "/").ends_with(relative)
}

fn codes(diagnostics: &[&Value]) -> Vec<i64> {
    codes_of(diagnostics.iter().copied())
}

fn codes_owned(diagnostics: &[Value]) -> Vec<i64> {
    codes_of(diagnostics.iter())
}

fn codes_of<'a>(diagnostics: impl Iterator<Item = &'a Value>) -> Vec<i64> {
    diagnostics
        .map(|diagnostic| {
            diagnostic["code"]
                .as_i64()
                .or_else(|| diagnostic["code"].as_u64().map(|code| code as i64))
                .unwrap_or_else(|| {
                    panic!("an ArkTS diagnostic carries a numeric code: {diagnostic}")
                })
        })
        .collect()
}

fn diagnostic_at<'a>(diagnostics: &[&'a Value], code: i64) -> &'a Value {
    diagnostics
        .iter()
        .copied()
        .find(|diagnostic| diagnostic["code"].as_i64() == Some(code))
        .unwrap_or_else(|| panic!("a diagnostic with code {code}: {diagnostics:?}"))
}

fn ordinary_struct_diagnostic(diagnostics: &[i64]) -> Option<i64> {
    diagnostics
        .iter()
        .copied()
        .find(|code| ORDINARY_STRUCT_DECORATORS.contains(code))
}

fn definition_locations(result: &Value) -> Vec<Value> {
    match result {
        Value::Null => Vec::new(),
        Value::Array(locations) => locations.clone(),
        Value::Object(_) => vec![result.clone()],
        other => panic!("an unexpected definition result: {other}"),
    }
}

fn notify(process: &mut native::NativeProcess, method: &str, params: Value) {
    process.send(Message::Notification(Notification::new(
        method.to_owned(),
        params,
    )));
}

/// The exact `lsp.hapx.binary.arguments` example the Zed extension README
/// documents. Parsing the JSON line keeps the claim about the documentation
/// executable: a README edit that stops naming the real flags fails the
/// process test below.
fn documented_zed_arguments() -> Vec<String> {
    let readme = fs::read_to_string(repo_root().join("editors/zed-arkts/README.md"))
        .expect("the Zed extension README");
    let line = readme
        .lines()
        .find(|line| line.contains("\"arguments\":"))
        .expect("the README documents lsp.hapx.binary.arguments");
    let start = line.find('[').expect("the documented argument array");
    let end = line.rfind(']').expect("the documented argument array ends");
    serde_json::from_str(&line[start..=end]).expect("the documented arguments are JSON")
}

// --------------------------------------------------------------------- CLI

#[test]
fn cli_check_routes_each_module_and_preserves_typescript_sources() {
    let _session = session_guard();
    let project = MixedProject::new();

    let (status, document) = project.check(None, true);
    assert_eq!(
        status, 1,
        "the mixed project has the static and ordinary diagnostics the run reports"
    );
    assert_eq!(
        document["completeness"]["complete"], true,
        "the hermetic SDK makes the run complete: {}",
        document["completeness"]
    );
    let page = arkts_diagnostics(&document, PAGE);
    assert_eq!(codes(&page), vec![STATIC_ASSIGNMENT]);
    let assignment = diagnostic_at(&page, STATIC_ASSIGNMENT);
    assert_eq!(assignment["line"], 5);
    assert_eq!(assignment["column"], 21);
    assert_eq!(
        assignment["message"],
        "Type 'double' cannot be assigned to type 'int'"
    );
    assert!(
        !page
            .iter()
            .any(|diagnostic| diagnostic["code"] == ORDINARY_CHAR_SYNTAX),
        "the project declaration selects static ETS, which accepts `c'a'`: {page:?}"
    );
    let legacy = arkts_diagnostics(&document, LEGACY);
    assert!(
        ordinary_struct_diagnostic(&codes(&legacy)).is_some(),
        "the legacy module keeps ordinary ArkTS diagnostics: {legacy:?}"
    );
    for typescript in [MODEL, BARREL, TYPES] {
        assert!(
            arkts_diagnostics(&document, typescript).is_empty(),
            "{typescript} must keep its TypeScript grammar"
        );
    }

    let (status, ordinary) = project.check(Some("arkts"), true);
    assert_eq!(status, 1);
    let page = arkts_diagnostics(&ordinary, PAGE);
    assert_eq!(codes(&page), vec![ORDINARY_CHAR_SYNTAX]);
    assert_eq!(diagnostic_at(&page, ORDINARY_CHAR_SYNTAX)["line"], 4);
    assert_eq!(diagnostic_at(&page, ORDINARY_CHAR_SYNTAX)["column"], 24);
    assert!(
        !page
            .iter()
            .any(|diagnostic| diagnostic["code"] == STATIC_ASSIGNMENT),
        "an explicit arkts selection does not run the static semantic stage"
    );
    for package in [PACKAGE_A, PACKAGE_B] {
        assert_eq!(
            codes(&arkts_diagnostics(&ordinary, package)),
            vec![ORDINARY_CHAR_SYNTAX],
            "{package} is not a package module under ArkTS 1.1"
        );
    }
    assert!(
        !arkts_diagnostics(&ordinary, LEGACY).is_empty(),
        "the ordinary module remains ordinary under the same explicit selection"
    );
    for typescript in [MODEL, BARREL, TYPES] {
        assert!(
            arkts_diagnostics(&ordinary, typescript).is_empty(),
            "{typescript} is unchanged by `--lang arkts`"
        );
    }

    let (status, static_ets) = project.check(Some("ets-static"), true);
    assert_eq!(status, 1);
    assert_eq!(
        codes(&arkts_diagnostics(&static_ets, PAGE)),
        vec![STATIC_ASSIGNMENT],
        "an explicit static selection accepts the character literal and keeps the semantic check"
    );
    for package in [PACKAGE_A, PACKAGE_B] {
        assert!(
            arkts_diagnostics(&static_ets, package).is_empty(),
            "{package} parses as a package module under the explicit static selection"
        );
    }
    assert!(
        arkts_diagnostics(&static_ets, LEGACY).is_empty(),
        "`--lang ets-static` overrides the legacy module's ArkTS 1.1 declaration"
    );
}

#[test]
fn a_missing_toolchain_keeps_the_static_diagnostics_it_can_prove() {
    let _session = session_guard();
    let project = MixedProject::new();
    project.register_missing_toolchain();
    let (status, document) = project.check(None, false);

    assert_eq!(status, 3, "an incomplete check exits 3: {document}");
    assert_eq!(document["context"]["sdk"]["status"], "missing");
    assert_eq!(
        document["context"]["sdk"]["toolchain"]["name"],
        native::CONTROLLED_MISSING_TOOLCHAIN,
        "the missing SDK comes from the controlled registration, not host discovery"
    );
    assert_eq!(document["completeness"]["complete"], false);
    assert!(
        document["completeness"]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("SDK is missing"),
        "the incomplete reason names the missing SDK: {}",
        document["completeness"]["reason"]
    );
    let page = arkts_diagnostics(&document, PAGE);
    assert_eq!(
        codes(&page),
        vec![STATIC_ASSIGNMENT],
        "syntax and the file-local static semantic rule do not need an SDK"
    );
    assert!(
        !page
            .iter()
            .any(|diagnostic| diagnostic["code"] == ORDINARY_CHAR_SYNTAX),
        "the missing toolchain does not silently fall back to ArkTS 1.1"
    );
    assert!(
        document["diagnostics"]
            .as_array()
            .is_some_and(
                |diagnostics| diagnostics.iter().all(|diagnostic| !diagnostic["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("cannot find name"))
            ),
        "a missing SDK is reported as incompleteness, not as invented unresolved-name errors: {document}"
    );
}

#[test]
fn a_host_deveco_bundle_cannot_select_itself_in_a_hermetic_check() {
    let _session = session_guard();
    let project = MixedProject::new();
    write_fake_deveco_bundle(&project.home);

    let (status, document) = project.check(None, false);
    assert_eq!(status, 3, "the run stays incomplete: {document}");
    assert_eq!(document["context"]["sdk"]["status"], "missing");
    assert!(
        document["context"]["sdk"]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("no DevEco Studio or Command Line Tools installation was found"),
        "the host bundle was not selected: {}",
        document["context"]["sdk"]["reason"]
    );
    assert!(
        document["context"]["sdk"]["toolchain"].is_null(),
        "no host toolchain was selected: {}",
        document["context"]["sdk"]["toolchain"]
    );
}

#[test]
fn cli_code_queries_use_package_scope_and_switch_modes() {
    let _session = session_guard();
    let project = MixedProject::new();
    let (status, static_definition) = project.definition(Some("ets-static"));
    assert_eq!(status, 0, "the static query is complete");
    assert_eq!(static_definition["status"], "ok");
    let locations = static_definition["result"]["locations"]
        .as_array()
        .expect("a definition location list");
    assert_eq!(locations.len(), 1);
    assert!(
        locations[0]["file"]
            .as_str()
            .is_some_and(|file| ends_with_relative(file, PACKAGE_A)),
        "the package member resolves to its declaration: {}",
        locations[0]["file"]
    );
    assert_eq!(locations[0]["range"]["start"]["line"], 3);
    assert_eq!(locations[0]["range"]["start"]["column"], 14);
    assert_eq!(locations[0]["protocolRange"]["start"]["line"], 2);
    assert_eq!(locations[0]["protocolRange"]["start"]["character"], 13);

    let package_b = project.path(PACKAGE_B).to_string_lossy().into_owned();
    let (status, hover) = project.code(
        &["hover", package_b.as_str(), "--at", "3:15"],
        Some("ets-static"),
    );
    assert_eq!(status, 0);
    assert!(
        hover["result"]["contents"]["value"]
            .as_str()
            .unwrap_or_default()
            .contains("class Item"),
        "hover reaches the package declaration: {hover}"
    );
    assert!(
        hover["result"]["contents"]["value"]
            .as_str()
            .unwrap_or_default()
            .contains("a.ets"),
        "hover names the declaring file: {hover}"
    );

    let page = project.path(PAGE).to_string_lossy().into_owned();
    let (status, completion) = project.code(
        &["completion", page.as_str(), "--at", "3:30"],
        Some("ets-static"),
    );
    assert_eq!(status, 0);
    let labels: Vec<&str> = completion["result"]["items"]
        .as_array()
        .expect("completion items")
        .iter()
        .filter_map(|item| item["label"].as_str())
        .collect();
    assert!(
        labels.contains(&"name: string"),
        "completion follows the `.ts` barrel into the `.d.ts` member: {labels:?}"
    );

    let (status, ordinary) = project.definition(Some("arkts"));
    assert_eq!(status, 0);
    assert_eq!(ordinary["status"], "empty");
    assert_eq!(ordinary["result"]["locations"], json!([]));

    let model = project.path(MODEL).to_string_lossy().into_owned();
    let (status, ordinary_hover) =
        project.code(&["hover", model.as_str(), "--at", "1:18"], Some("arkts"));
    let (_, static_hover) = project.code(
        &["hover", model.as_str(), "--at", "1:18"],
        Some("ets-static"),
    );
    assert_eq!(status, 0);
    assert_eq!(
        ordinary_hover["result"], static_hover["result"],
        "the `.ts` file's answer is identical under both `.ets` grammars"
    );

    let (_, static_again) = project.definition(Some("ets-static"));
    assert_eq!(
        static_again["status"], "ok",
        "an explicit static query after an ArkTS query selects the static mode again"
    );
    assert_eq!(
        definition_locations(&static_again["result"]["locations"]).len(),
        1
    );
}

// ------------------------------------------------------------------- stdio

#[test]
fn a_stdio_session_routes_modes_and_answers_editor_queries() {
    let _session = session_guard();
    let project = MixedProject::new();
    let mut process = project.start(&[]);
    project.initialize(&mut process);
    project.open(&mut process, PAGE, "ets");
    project.open(&mut process, LEGACY, "ets");
    project.open(&mut process, MODEL, "typescript");
    project.open(&mut process, PACKAGE_B, "ets");

    assert_eq!(
        project.diagnostics(&mut process, 2, PAGE),
        vec![STATIC_ASSIGNMENT]
    );
    let legacy = project.diagnostics(&mut process, 3, LEGACY);
    assert!(
        ordinary_struct_diagnostic(&legacy).is_some(),
        "the ordinary module keeps its ArkTS 1.1 diagnostics: {legacy:?}"
    );
    assert!(
        !legacy.contains(&STATIC_ASSIGNMENT),
        "the static semantic stage does not move into the legacy module"
    );
    assert!(
        project.diagnostics(&mut process, 4, MODEL).is_empty(),
        "the `.ts` source is not parsed by the `.ets` grammar"
    );

    let definition = definition_locations(&native::request(
        &mut process,
        5,
        "textDocument/definition",
        json!({
            "textDocument": { "uri": project.uri(PACKAGE_B) },
            "position": { "line": 2, "character": 14 }
        }),
    ));
    assert_eq!(definition.len(), 1);
    assert_eq!(definition[0]["range"]["start"]["line"], 2);
    assert_eq!(definition[0]["range"]["start"]["character"], 13);

    let hover = native::hover_markdown(&native::request(
        &mut process,
        6,
        "textDocument/hover",
        json!({
            "textDocument": { "uri": project.uri(PACKAGE_B) },
            "position": { "line": 2, "character": 14 }
        }),
    ));
    assert!(hover.contains("class Item"), "hover: {hover}");
    assert!(hover.contains("a.ets"), "hover names the file: {hover}");

    let (items, _) = native::completion_items(&native::request(
        &mut process,
        7,
        "textDocument/completion",
        json!({
            "textDocument": { "uri": project.uri(PAGE) },
            "position": { "line": 2, "character": 29 }
        }),
    ));
    let labels = native::labels(&items);
    assert!(
        labels.contains(&"name: string".to_owned()),
        "member completion follows the barrel: {labels:?}"
    );

    // The grammar is fixed by `initialize`/`--lang`: a configuration
    // notification carrying the opposite grammar must not move this session.
    // This pins the observable answer; it does not claim the notification was
    // accepted or that a restart was performed.
    notify(
        &mut process,
        "workspace/didChangeConfiguration",
        json!({ "settings": { "hapx": { "languageMode": "arkts" } } }),
    );
    assert_eq!(
        project.diagnostics(&mut process, 8, PAGE),
        vec![STATIC_ASSIGNMENT],
        "a configuration payload asking for ArkTS 1.1 does not move this static session"
    );

    // A watched build-profile edit is different: the project declaration is
    // re-read, so the entry module moves to ArkTS 1.1 while the shared module
    // stays ordinary.
    project.replace_build_profile_version("\"arkTSVersion\": \"1.2\"", "\"arkTSVersion\": \"1.1\"");
    notify(
        &mut process,
        "workspace/didChangeWatchedFiles",
        json!({
            "changes": [{
                "uri": project.uri("build-profile.json5"),
                "type": 2
            }]
        }),
    );
    assert_eq!(
        project.diagnostics(&mut process, 9, PAGE),
        vec![ORDINARY_CHAR_SYNTAX],
        "the watched project declaration moves the page to ArkTS 1.1"
    );
    assert!(
        ordinary_struct_diagnostic(&project.diagnostics(&mut process, 10, LEGACY)).is_some(),
        "the legacy module stays ordinary"
    );
    process.shutdown_and_exit(99);
}

#[test]
fn restarting_a_session_applies_the_new_grammar() {
    let _session = session_guard();
    let project = MixedProject::new();

    let (arkts_page, arkts_definition) = project.session_probe("arkts");
    assert_eq!(arkts_page, vec![ORDINARY_CHAR_SYNTAX]);
    assert_eq!(arkts_definition, 0);

    let (static_page, static_definition) = project.session_probe("ets-static");
    assert_eq!(static_page, vec![STATIC_ASSIGNMENT]);
    assert_eq!(
        static_definition, 1,
        "the restarted session applies the explicit static grammar"
    );

    let (arkts_again_page, arkts_again_definition) = project.session_probe("arkts");
    assert_eq!(
        arkts_again_page,
        vec![ORDINARY_CHAR_SYNTAX],
        "a third process given the ArkTS grammar parses the page as ordinary ArkTS"
    );
    assert_eq!(
        arkts_again_definition, 0,
        "a third process given the ArkTS grammar answers no static package definition"
    );
}

#[test]
fn a_persistent_surface_index_is_keyed_by_the_session_grammar() {
    let _session = session_guard();
    let project = MixedProject::new();

    let first_static = project.persistent_index_probe("ets-static");
    assert_eq!(first_static.page, vec![STATIC_ASSIGNMENT]);
    assert_eq!(first_static.stat("enabled"), 1);
    assert!(
        first_static.stat("files") >= 2,
        "the published generation holds the project files: {}",
        first_static.index
    );
    assert_eq!(first_static.stat("rebuilds"), 1);
    assert_eq!(first_static.stat("warm_hits"), 0);
    assert_eq!(first_static.stat("publish_failures"), 0);
    assert!(
        first_static.stat("shards") >= 1,
        "the index publishes at least one shard: {}",
        first_static.index
    );
    assert!(first_static.manifest, "the generation publishes a manifest");
    assert!(
        first_static.shards >= 1,
        "the generation writes at least one shard file"
    );
    assert!(
        first_static.files > first_static.shards,
        "the generation writes its manifest beside its shard files: {}",
        first_static.files
    );

    // Same grammar, new process: the persisted generation is read back, not
    // rebuilt. This is the proof the cache is actually exercised.
    let warm_static = project.persistent_index_probe("ets-static");
    assert_eq!(warm_static.page, vec![STATIC_ASSIGNMENT]);
    assert_eq!(warm_static.name, first_static.name);
    assert_eq!(warm_static.stat("warm_hits"), 1);
    assert_eq!(warm_static.stat("rebuilds"), 0);
    assert_eq!(warm_static.stat("publish_failures"), 0);
    assert!(warm_static.manifest && warm_static.shards >= 1);

    // The opposite grammar must not reuse the static generation. Its identity
    // differs, it is rebuilt, and it supersedes the static generation on disk.
    let ordinary = project.persistent_index_probe("arkts");
    assert_eq!(ordinary.page, vec![ORDINARY_CHAR_SYNTAX]);
    assert_ne!(
        ordinary.name, first_static.name,
        "the two grammars publish distinct persistent generations"
    );
    assert_eq!(ordinary.stat("rebuilds"), 1);
    assert_eq!(ordinary.stat("warm_hits"), 0);
    assert_eq!(ordinary.stat("publish_failures"), 0);
    assert!(ordinary.stat("shards") >= 1);
    assert!(ordinary.manifest && ordinary.shards >= 1);

    // Returning to static has only the ArkTS generation on disk to look at; it
    // must rebuild its own static generation rather than warm-hit ArkTS.
    let static_return = project.persistent_index_probe("ets-static");
    assert_eq!(static_return.page, vec![STATIC_ASSIGNMENT]);
    assert_eq!(static_return.name, first_static.name);
    assert_eq!(static_return.stat("rebuilds"), 1);
    assert_eq!(static_return.stat("warm_hits"), 0);
    assert_eq!(static_return.stat("publish_failures"), 0);
    assert!(static_return.stat("shards") >= 1);
    assert!(static_return.manifest && static_return.shards >= 1);
}

#[test]
fn the_initialization_option_is_the_wire_equivalent_and_loses_to_the_cli() {
    let _session = session_guard();
    let project = MixedProject::new();

    // The project opts `entry` into static ETS, but the client's wire option
    // asks for ArkTS 1.1. The option must decide the session.
    let mut client_choice = project.start(&[]);
    project.initialize_with_options(
        &mut client_choice,
        json!({ "hapx": { "languageMode": "arkts" } }),
    );
    project.open(&mut client_choice, PAGE, "ets");
    assert_eq!(
        project.diagnostics(&mut client_choice, 2, PAGE),
        vec![ORDINARY_CHAR_SYNTAX],
        "initializationOptions.hapx.languageMode selects the session grammar"
    );
    client_choice.shutdown_and_exit(9);

    // The same client option cannot beat an explicit `--lang` on the command
    // line, which is the precedence the README documents.
    let mut cli_choice = project.start(&["--lang", "ets-static"]);
    project.initialize_with_options(
        &mut cli_choice,
        json!({ "hapx": { "languageMode": "arkts" } }),
    );
    project.open(&mut cli_choice, PAGE, "ets");
    assert_eq!(
        project.diagnostics(&mut cli_choice, 2, PAGE),
        vec![STATIC_ASSIGNMENT],
        "the command line wins over the client initialization option"
    );
    cli_choice.shutdown_and_exit(9);
}

// ---------------------------------------------------------- Zed arguments

#[test]
fn the_documented_zed_arguments_start_the_static_grammar() {
    let _session = session_guard();
    let documented = documented_zed_arguments();
    assert_eq!(
        documented,
        ["serve", "lsp", "--experimental", "--lang", "ets-static"],
        "the README example must be a complete replacement argument list"
    );
    let readme = fs::read_to_string(repo_root().join("editors/zed-arkts/README.md"))
        .expect("the Zed extension README");
    assert!(
        readme.contains("arkTSVersion"),
        "the extension documentation names the project opt-in"
    );
    assert!(
        readme.contains("initializationOptions.hapx.languageMode"),
        "the extension documentation names the wire equivalent"
    );

    let project = MixedProject::new();
    let extra: Vec<&str> = documented[2..].iter().map(String::as_str).collect();
    let mut process = project.start(&extra);
    project.initialize(&mut process);
    project.open(&mut process, PAGE, "ets");
    assert_eq!(
        project.diagnostics(&mut process, 2, PAGE),
        vec![STATIC_ASSIGNMENT],
        "the documented Zed argv selects static ETS over the wire"
    );
    process.shutdown_and_exit(9);
}

#[test]
fn the_root_readme_documents_the_same_mode_routing() {
    let readme = fs::read_to_string(repo_root().join("README.md")).expect("the root README");
    for claim in [
        "arkTSVersion",
        "--lang ets-static",
        "--lang arkts",
        "initializationOptions.hapx.languageMode",
    ] {
        assert!(
            readme.contains(claim),
            "the root README documents `{claim}`"
        );
    }
    let prose = readme.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        prose.contains(
            "uses the explicit static ETS grammar only when a selector names it, for example \
             the project's product declaration, `--lang ets-static`, or an LSP client's \
             `initializationOptions.hapx.languageMode`"
        ),
        "the README must present the selectors as examples, including the LSP option"
    );
}
