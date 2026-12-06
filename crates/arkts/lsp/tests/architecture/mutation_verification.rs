//! Bounded mutation verification for the symbol-identity / type-relation /
//! incremental-input test batch.
//!
//! The committed [`spec`] names 14 compilable, non-equivalent mutations in the
//! three rule domains (13 killed plus one registered equivalent). [`report`]
//! is the result of one **explicit** run of the runner below: for each mutation it records the
//! baseline SHA, the patch, the targeted command, the exit code, the failing
//! tests, the duration and the start time, and classifies the outcome as `killed`,
//! `compile_failure`, `timeout`, `not_run`, `survived` or `equivalent`.
//! Compile failures, timeouts, unexecuted entries and equivalent mutations are
//! never counted as killed.
//!
//! The default test path is fast and offline: it validates the spec, the
//! patch isolation/round-trip, the classifier, the cleanup path, the
//! missing-tool error and the committed report's consistency. The actual
//! mutation run is opt-in (`HAPX_MUTATION_RUN=1`) because it compiles the
//! crate once per mutation; it is deliberately not part of the default gate.
//!
//! Why this is bounded: only the three domains the issue names are mutated,
//! each mutation is a single textual edit with exactly one occurrence, and the
//! run happens in a disposable copy under `target/mutation-539/`; no source
//! file of the working tree is ever edited.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const SPEC: &str = include_str!("../mutation/spec.json");
const REPORT: &str = include_str!("../mutation/report.json");

const DOMAINS: [&str; 3] = ["symbol-identity", "type-relation", "incremental-input"];

#[derive(Deserialize)]
struct Spec {
    schema: u32,
    scope: String,
    mutations: Vec<Mutation>,
}

#[derive(Deserialize, Serialize, Clone)]
struct Mutation {
    id: String,
    domain: String,
    rule: String,
    file: String,
    find: String,
    replace: String,
    test: String,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    equivalent_reason: Option<String>,
    expect_survive: bool,
}

#[derive(Deserialize, Serialize)]
struct Report {
    baseline: String,
    head: String,
    started_at: String,
    denominator: usize,
    killed: usize,
    survived: usize,
    compile_failed: usize,
    timed_out: usize,
    not_run: usize,
    equivalent: usize,
    mutations: Vec<RunRecord>,
}

#[derive(Deserialize, Serialize)]
struct RunRecord {
    id: String,
    domain: String,
    rule: String,
    file: String,
    patch: String,
    command: String,
    exit_code: Option<i32>,
    duration_ms: u64,
    classification: String,
    hit_tests: Vec<String>,
    note: Option<String>,
    assertion: Option<String>,
}

fn spec() -> Spec {
    serde_json::from_str(SPEC).expect("the mutation spec parses")
}

fn report() -> Report {
    serde_json::from_str(REPORT).expect("the mutation report parses")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("crate lives under the repository root")
        .to_path_buf()
}

/// The five outcomes the issue asks to keep apart.
fn classify(exit_code: Option<i32>, log: &str, timed_out: bool, baseline_ok: bool) -> &'static str {
    if !baseline_ok {
        return "not_run";
    }
    if timed_out {
        return "timeout";
    }
    if log.contains("could not compile") || log.contains("error[E") {
        return "compile_failure";
    }
    match exit_code {
        Some(0) => "survived",
        Some(_) => {
            if hit_tests(log).is_empty() {
                // A non-zero exit without a failing test is an infrastructure
                // failure, not evidence the mutation was killed.
                "not_run"
            } else {
                "killed"
            }
        }
        None => "not_run",
    }
}

fn hit_tests(log: &str) -> Vec<String> {
    let mut hits: BTreeSet<String> = BTreeSet::new();
    for line in log.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("test ")
            && rest.ends_with(" ... FAILED")
        {
            let name = rest.trim_end_matches(" ... FAILED");
            if !name.is_empty() {
                hits.insert(name.to_string());
            }
        }
    }
    hits.into_iter().collect()
}

/// A scratch directory that removes itself on drop, including when a run
/// fails half-way through.
struct Isolate {
    path: PathBuf,
}

impl Drop for Isolate {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn copy_tree(source: &Path, target: &Path) {
    fs::create_dir_all(target).expect("create isolate dir");
    for entry in fs::read_dir(source).expect("read source dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some("target" | ".git" | ".worktrees" | "node_modules")
        ) {
            continue;
        }
        let from = entry.path();
        let to = target.join(&name);
        if entry.file_type().expect("file type").is_dir() {
            copy_tree(&from, &to);
        } else {
            fs::copy(&from, &to).expect("copy fixture file");
        }
    }
}

fn cargo_args(mutation: &Mutation) -> Vec<String> {
    let mut args = vec![
        "test".to_string(),
        "-p".to_string(),
        "arkts-lsp".to_string(),
    ];
    if mutation.test == "lib" {
        args.push("--lib".to_string());
    } else {
        args.push("--test".to_string());
        args.push(mutation.test.clone());
    }
    if let Some(filter) = &mutation.filter {
        args.push(filter.clone());
    }
    args
}

fn run_cargo_test(
    cwd: &Path,
    target_dir: &Path,
    args: &[String],
    timeout: Duration,
) -> (Option<i32>, String, bool, u64) {
    let started = Instant::now();
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut child = spawn_tool(
        "cargo",
        &borrowed,
        Some(cwd),
        None,
        &[("CARGO_TARGET_DIR", target_dir.as_os_str())],
    )
    .unwrap_or_else(|error| panic!("{error}"));
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait().expect("poll child") {
            Some(status) => break Some(status),
            None if Instant::now() >= deadline => {
                timed_out = true;
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            None => std::thread::sleep(Duration::from_millis(200)),
        }
    };
    let output = child.wait_with_output().expect("collect output");
    let mut log = String::from_utf8_lossy(&output.stdout).into_owned();
    log.push_str(&String::from_utf8_lossy(&output.stderr));
    (
        status.and_then(|status| status.code()),
        log,
        timed_out,
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    )
}

fn git_head(root: &Path) -> String {
    let root = root.to_str().expect("a UTF-8 worktree path");
    let child = spawn_tool("git", &["-C", root, "rev-parse", "HEAD"], None, None, &[])
        .unwrap_or_else(|error| panic!("{error}"));
    let output = child.wait_with_output().expect("git rev-parse output");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// The explicit full run. It is only reachable with `HAPX_MUTATION_RUN=1`.
fn run_mutations() -> Report {
    let root = repo_root();
    let scratch = root.join("target/mutation-539");
    let isolate = Isolate {
        path: scratch.join("isolate"),
    };
    let _ = fs::remove_dir_all(&scratch);
    copy_tree(&root, &isolate.path);
    let target_dir = scratch.join("target");
    let spec = spec();

    // Baseline: each targeted test file must pass before any patch.
    let mut baselines = std::collections::BTreeMap::new();
    for mutation in &spec.mutations {
        let args = cargo_args(mutation);
        if baselines.contains_key(&args) {
            continue;
        }
        let (exit, log, timed_out, _) =
            run_cargo_test(&isolate.path, &target_dir, &args, Duration::from_secs(1800));
        let ok = !timed_out && exit == Some(0);
        assert!(
            ok,
            "baseline `cargo {}` must pass before mutating:\n{}",
            args.join(" "),
            log
        );
        baselines.insert(args.clone(), ok);
    }

    let mut records = Vec::new();
    for mutation in &spec.mutations {
        let path = isolate.path.join(&mutation.file);
        let original = fs::read_to_string(&path).expect("read mutated file");
        let occurrences = original.matches(&mutation.find).count();
        assert_eq!(
            occurrences, 1,
            "{}: the patch must match exactly one place",
            mutation.id
        );
        let patched = original.replacen(&mutation.find, &mutation.replace, 1);
        fs::write(&path, &patched).expect("write patched file");
        let args = cargo_args(mutation);
        let (exit, log, timed_out, duration) =
            run_cargo_test(&isolate.path, &target_dir, &args, Duration::from_secs(600));
        fs::write(&path, &original).expect("restore original file");
        assert_eq!(
            fs::read_to_string(&path).expect("reread restored file"),
            original,
            "{}: the isolate must be restored after the mutation",
            mutation.id
        );
        let classification = if exit == Some(0) && mutation.equivalent_reason.is_some() {
            "equivalent"
        } else {
            classify(exit, &log, timed_out, true)
        };
        let hits = hit_tests(&log);
        records.push(RunRecord {
            id: mutation.id.clone(),
            domain: mutation.domain.clone(),
            rule: mutation.rule.clone(),
            file: mutation.file.clone(),
            patch: format!("- {}\n+ {}", mutation.find, mutation.replace),
            command: format!("cargo {}", args.join(" ")),
            exit_code: exit,
            duration_ms: duration,
            classification: classification.to_string(),
            hit_tests: hits.clone(),
            note: if classification == "killed" && hits.is_empty() {
                Some("non-zero without a failing test — not counted as killed".to_string())
            } else if classification == "equivalent" {
                mutation.equivalent_reason.clone()
            } else {
                None
            },
            assertion: None,
        });
    }
    drop(isolate);
    let _ = fs::remove_dir_all(&scratch);
    assert!(
        !scratch.exists(),
        "the explicit run removes its isolate and patch directory"
    );

    let count = |wanted: &str| {
        records
            .iter()
            .filter(|r| r.classification == wanted)
            .count()
    };
    Report {
        baseline: git_head(&root),
        head: git_head(&root),
        started_at: format!(
            "unix:{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0)
        ),
        denominator: records.len(),
        killed: count("killed"),
        survived: count("survived"),
        compile_failed: count("compile_failure"),
        timed_out: count("timeout"),
        not_run: count("not_run"),
        equivalent: count("equivalent"),
        mutations: records,
    }
}

// ---------------------------------------------------------------- the tests

#[test]
fn the_spec_is_bounded_and_every_patch_applies_to_exactly_one_place() {
    let spec = spec();
    assert_eq!(spec.schema, 1);
    assert_eq!(spec.scope, "mutation-verification");
    assert!(
        spec.mutations.len() >= 12,
        "at least 12 mutations, found {}",
        spec.mutations.len()
    );
    let mut per_domain = std::collections::BTreeMap::new();
    let mut ids = BTreeSet::new();
    let sources: Vec<(PathBuf, u64, Option<std::time::SystemTime>)> = spec
        .mutations
        .iter()
        .map(|mutation| {
            let path = repo_root().join(&mutation.file);
            let metadata = fs::metadata(&path).expect("read source metadata");
            (path, metadata.len(), metadata.modified().ok())
        })
        .collect();
    for mutation in &spec.mutations {
        assert!(
            ids.insert(mutation.id.clone()),
            "{}: unique id",
            mutation.id
        );
        assert!(
            DOMAINS.contains(&mutation.domain.as_str()),
            "{}: known domain",
            mutation.id
        );
        *per_domain.entry(mutation.domain.clone()).or_insert(0) += 1;
        assert_ne!(
            mutation.find, mutation.replace,
            "{}: a real change",
            mutation.id
        );
        assert!(
            mutation.test == "lib"
                || mutation
                    .test
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_'),
            "{}: a Cargo test target name or `lib`",
            mutation.id
        );
        let path = repo_root().join(&mutation.file);
        let content = fs::read_to_string(&path).expect("read mutated file");
        assert_eq!(
            content.matches(&mutation.find).count(),
            1,
            "{}: exactly one match in {}",
            mutation.id,
            mutation.file
        );
        // Patch isolation is proved in memory: the contract test must never
        // write a real worktree source. The runner's own
        // isolation copies the tree first.
        let patched = content.replacen(&mutation.find, &mutation.replace, 1);
        assert_ne!(patched, content);
        assert!(!patched.is_empty());
        assert_eq!(
            patched.replacen(&mutation.replace, &mutation.find, 1),
            content,
            "{}: the patch round-trips in memory",
            mutation.id
        );
    }
    for domain in DOMAINS {
        assert!(
            per_domain.get(domain).copied().unwrap_or(0) >= 4,
            "{domain}: at least 4 mutations"
        );
    }
    // The default gate is read-only: no source byte or mtime moved.
    for (path, len, modified) in sources {
        let metadata = fs::metadata(&path).expect("reread source metadata");
        assert_eq!(metadata.len(), len, "{}: size unchanged", path.display());
        assert_eq!(
            metadata.modified().ok(),
            modified,
            "{}: mtime unchanged (the contract test must not write sources)",
            path.display()
        );
    }
}

#[test]
fn classification_keeps_the_five_outcomes_apart() {
    assert_eq!(
        classify(Some(1), "test x ... FAILED", false, true),
        "killed"
    );
    assert_eq!(
        classify(Some(101), "error[E0308]: mismatched types", false, true),
        "compile_failure"
    );
    assert_eq!(classify(None, "", true, true), "timeout");
    assert_eq!(classify(Some(0), "", false, false), "not_run");
    assert_eq!(
        classify(Some(1), "cargo metadata failed", false, true),
        "not_run"
    );
    assert_eq!(classify(Some(0), "", false, true), "survived");
    assert_eq!(
        classify(Some(1), "test a ... ok\n\nfailures:", false, true),
        "not_run"
    );
}

#[test]
fn a_failed_run_still_cleans_its_isolate() {
    let scratch =
        std::env::temp_dir().join(format!("hapx-mutation-cleanup-{}", std::process::id()));
    let isolate = Isolate {
        path: scratch.clone(),
    };
    fs::create_dir_all(&isolate.path).expect("create isolate");
    fs::write(isolate.path.join("canary"), "x").expect("canary");
    let result: Result<(), &'static str> = Err("simulated mid-run failure");
    drop(isolate); // the guard is the cleanup path under test
    assert!(result.is_err());
    assert!(!scratch.exists(), "the failed run's isolate is removed");
}

/// Spawn a tool the runner itself uses. The error names the tool and the
/// command, so a missing `cargo`/`git` fails clearly instead of presenting as
/// a mutation outcome.
fn spawn_tool(
    tool: &str,
    args: &[&str],
    cwd: Option<&Path>,
    path_override: Option<&OsStr>,
    envs: &[(&str, &OsStr)],
) -> Result<Child, String> {
    let mut command = Command::new(tool);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    if let Some(path) = path_override {
        command.env("PATH", path);
    }
    for (key, value) in envs {
        command.env(key, value);
    }
    command
        .spawn()
        .map_err(|error| format!("failed to start {tool} ({args:?}): {error}"))
}

/// Rust resolves `Command::new("cargo")` against the parent process's PATH on
/// Windows, so a child-only PATH override cannot make the tool absent there.
/// The Unix run pins the PATH behaviour.
#[cfg(unix)]
#[test]
fn a_missing_tool_fails_with_its_own_path() {
    // The runner spawns `cargo` and `git` through this helper; with an empty
    // PATH the failure names the tool instead of masquerading as a mutation
    // outcome.
    let error = spawn_tool(
        "cargo",
        &["--version"],
        None,
        Some(OsStr::new("/nonexistent/hapx-mutation-path")),
        &[],
    )
    .expect_err("a missing cargo must fail");
    assert!(
        error.contains("failed to start cargo"),
        "the error names the missing tool: {error}"
    );
    assert!(error.contains("cargo"), "{error}");
}

#[test]
fn the_committed_report_matches_the_spec() {
    let spec = spec();
    let report = report();
    assert_eq!(report.denominator, spec.mutations.len());
    assert_eq!(report.mutations.len(), report.denominator);
    let classified = report.killed
        + report.survived
        + report.compile_failed
        + report.timed_out
        + report.not_run
        + report.equivalent;
    assert_eq!(
        classified, report.denominator,
        "every mutation has exactly one outcome"
    );
    assert_eq!(report.baseline.len(), 40, "a full baseline SHA");
    assert!(
        !report.started_at.is_empty(),
        "the report records when the run started"
    );
    assert!(
        report.started_at.starts_with("unix:"),
        "{}",
        report.started_at
    );
    assert!(report.baseline.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(report.head, report.baseline);
    let spec_ids: BTreeSet<&str> = spec.mutations.iter().map(|m| m.id.as_str()).collect();
    let report_ids: BTreeSet<&str> = report.mutations.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(spec_ids, report_ids, "one record per spec id");
    for record in &report.mutations {
        assert!(
            record.command.starts_with("cargo test -p arkts-lsp "),
            "{}: a targeted command",
            record.id
        );
        assert!(
            DOMAINS.contains(&record.domain.as_str()),
            "{}: a known domain",
            record.id
        );
        match record.classification.as_str() {
            "killed" => assert!(
                !record.hit_tests.is_empty(),
                "{}: killed only with a failing semantic test",
                record.id
            ),
            "survived" | "equivalent" => assert!(
                record.assertion.is_some() || record.note.is_some(),
                "{}: a survivor/equivalence is explained",
                record.id
            ),
            "compile_failure" | "timeout" | "not_run" => {}
            other => panic!("{}: unknown classification {other}", record.id),
        }
    }
    assert_eq!(
        report.killed
            + report.survived
            + report.compile_failed
            + report.timed_out
            + report.not_run
            + report.equivalent,
        report.denominator
    );
}

#[test]
fn the_full_run_is_opt_in() {
    if std::env::var("HAPX_MUTATION_RUN").as_deref() != Ok("1") {
        // The default path keeps the committed report honest without
        // compiling anything; the explicit run is the documented command.
        assert!(!report().mutations.is_empty());
        return;
    }
    let report = run_mutations();
    let json = serde_json::to_string_pretty(&report).expect("serialize report");
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mutation/report.json");
    fs::write(&path, json + "\n").expect("write report");
    assert!(report.killed >= 1, "at least one mutation is killed");
}
