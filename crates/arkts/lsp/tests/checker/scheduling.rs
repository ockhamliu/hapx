//! The checker's module-SCC schedule, its bounded parallelism, and its
//! per-group state release (architecture §13).
//!
//! Architecture §13 asks for module-SCC scheduling, bounded parallelism and
//! per-group body/inference release, without keeping the whole project's CST
//! resident for "check everything". This file holds the measurement half of that
//! sentence — the schedule, the bound and the release, each pinned by something
//! observable rather than by a comment.
//!
//! What is pinned here:
//!
//! * **The schedule is the module graph's SCCs, restricted to the targets.**
//!   A fixture whose `A.ets` and `B.ets` import each other, whose `C.ets`
//!   imports `A.ets`, and whose `D.ets` imports nothing, plans as
//!   `[[A, B], [C], [D]]` — the cycle is *one* group, and the group that
//!   depends on it comes after it.
//! * **The order is deterministic and documented**: dependency-first, ties by
//!   the path of the group's first target, with no iteration order of any hash
//!   map anywhere on the path. The same fixture plans identically across
//!   sessions, across runs of one session, and across scheduling bounds.
//! * **The bound is real**: `max_in_flight` never exceeds the configured
//!   bound, and it *reaches* `min(bound, group size)` on a group wide enough
//!   to be parallelised, on a fixture whose cycle gives the checker a six-
//!   target group. `worker_threads` names how many workers actually checked a
//!   target — structurally every worker of a group at least that wide, because
//!   each worker's first target is its own index — and `joined_workers` names
//!   how many of them the group's **rendezvous** released, before the group's
//!   first target was claimed. The rendezvous is a gate, not a request: it opens
//!   only once every worker of the set has arrived, so "the width is not a
//!   verbal claim" is a guarantee this file holds the pool to rather than an
//!   observation that happens to hold on an idle machine.
//! * **The output does not depend on any of it**: the same disk state renders
//!   byte-identically under the serial bound and under a wide one, and the
//!   binary's stdout+stderr are byte-identical from two different working
//!   directories.
//! * **State is released per group**: one workspace is opened and dropped per
//!   group, and the largest number of per-target answers held at once is the
//!   largest *group*, never the project.
//! * **Planning is chunked**: reading the dependency graph never holds more
//!   than one chunk of modules (CST, ItemTree, DefMap, scope) at once, and a
//!   load that published nothing plans nothing and reads nothing.
//!
//! Fixtures are hermetic temporary projects on this machine only (design §17):
//! no user directory, no network, no DevEco installation. The CLI cases execute
//! the built `arkts_check` binary (`CARGO_BIN_EXE_arkts_check`); the session
//! cases drive [`CheckSession`] in process.

use std::path::{Path, PathBuf};
use std::process::Command;

use arkts_lsp::analysis::check::CheckProfile;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::query::{QueryKind, QueryStat};
use arkts_lsp::check::batch::{DEFAULT_PARALLELISM, MAX_PARALLELISM};
use arkts_lsp::check::{
    CheckReport, CheckSession, Format, PLANNING_CHUNK_TARGETS, ScheduleGroup, render,
};
use arkts_lsp_test_support::cli::exit_code;
use arkts_lsp_test_support::cli::stderr;
use arkts_lsp_test_support::cli::stdout;

// ---------------------------------------------------------------- fixture

/// `build-profile.json5`: one product, one module under `./entry`.
const BUILD_PROFILE: &str = r#"{
  "app": {
    "products": [
      {
        "name": "default",
        "targetSdkVersion": "6.0.2(22)",
        "compatibleSdkVersion": "6.0.2(22)",
        "runtimeOS": "HarmonyOS"
      }
    ]
  },
  "modules": [
    {
      "name": "entry",
      "srcPath": "./entry",
      "targets": [{ "name": "default", "applyToProducts": ["default"] }]
    }
  ]
}
"#;

/// `entry/src/main/module.json5`.
const MODULE_MANIFEST: &str = r#"{
  "name": "entry",
  "type": "entry",
  "srcEntry": "./ets/entryability/EntryAbility.ets",
  "deviceTypes": ["phone"],
  "deliveryWithInstall": true,
  "installationFree": false
}
"#;

/// `AppScope/app.json5` (optional for discovery, but its absence is a soft
/// project warning, so a fixture that claims to be clean writes it).
const APP_SCOPE: &str = r#"{
  "app": {
    "bundleName": "com.example.check",
    "versionCode": 1,
    "versionName": "1.0.0"
  }
}
"#;

/// `entry/oh-package.json5`: the module's own package manifest.
const OH_PACKAGE: &str = r#"{
  "name": "entry",
  "version": "1.0.0",
  "dependencies": {}
}
"#;

/// `entry/oh_modules/.ohpm/lock.json5`: the empty dependency lock a project
/// without installed packages still carries.
const LOCK_FILE: &str = r#"{
  "packages": {}
}
"#;

/// The source root of every fixture target.
const DIR: &str = "entry/src/main/ets/pages";

/// How much filler each file of the wide-cycle fixture carries.
///
/// The filler is not decoration: the concurrency observation below
/// (`worker_threads`) is only meaningful if checking one target takes long
/// enough that the worker set is really exercised, rather than one worker
/// draining a queue of microsecond-sized tasks inside a single scheduling
/// quantum.
const FILLER_LINES: usize = 400;

/// How many times the rendezvous pin re-runs a fresh session over the
/// six-target group.
///
/// The gate opens on the last arrival, so repetition is not what makes the pin
/// reliable — it is what shows the release is a property of the pool rather
/// than a single lucky observation.
const RENDEZVOUS_REPEATS: usize = 8;

/// A temporary HarmonyOS project plus an isolated (usually empty) SDK root.
struct Fixture {
    project: tempfile::TempDir,
    sdk: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        let fixture = Fixture {
            project: tempfile::tempdir().expect("project tempdir"),
            sdk: tempfile::tempdir().expect("sdk tempdir"),
        };
        fixture.write("build-profile.json5", BUILD_PROFILE);
        fixture.write("AppScope/app.json5", APP_SCOPE);
        fixture.write("entry/src/main/module.json5", MODULE_MANIFEST);
        fixture.write("entry/oh-package.json5", OH_PACKAGE);
        fixture.write("entry/oh_modules/.ohpm/lock.json5", LOCK_FILE);
        fixture
    }

    fn root(&self) -> &Path {
        self.project.path()
    }

    fn sdk_root(&self) -> &Path {
        self.sdk.path()
    }

    /// Write `rel` below the project root, creating parent directories.
    fn write(&self, rel: &str, text: &str) {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture directory");
        }
        std::fs::write(&path, text).expect("write fixture file");
    }

    /// An open session over this fixture with the default scheduling bound.
    fn session(&self, profile: CheckProfile, budget: LoadBudget) -> CheckSession {
        CheckSession::new(self.root(), self.sdk_root(), profile, budget)
            .expect("the fixture must be a discoverable project")
    }

    /// The checker binary cargo built for this test.
    ///
    /// The path is resolved at **compile time** (`env!`), which is where cargo
    /// provides it for an integration test of a package with that binary target.
    /// A runtime `env::var_os` lookup reads whatever the invoking shell happens
    /// to export, so a test binary run outside `cargo test` fails every CLI case
    /// with the false message "no `arkts_check` binary is built" — and a pin must
    /// never report a defect that is only about how it was invoked.
    fn checker_binary() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_arkts_check"))
    }

    /// A checker invocation rooted at this fixture.
    fn cli(&self) -> Command {
        let mut command = Command::new(Fixture::checker_binary());
        command
            .arg("--project-root")
            .arg(self.root())
            .arg("--sdk-root")
            .arg(self.sdk_root());
        command
    }
}

// ------------------------------------------------------------- fixture text

/// One fixture file: `import { <alias> } from './<name>'` for each dependency,
/// one exported binding per dependency (so the imports are used and the module
/// is well-formed), and `FILLER_LINES` inert declarations.
fn module_source(name: &str, dependencies: &[&str]) -> String {
    let mut text = String::new();
    for (index, dependency) in dependencies.iter().enumerate() {
        text.push_str(&format!(
            "import {{ value as {name}_dep{index} }} from './{dependency}';\n"
        ));
    }
    text.push_str("export const value = 1;\n");
    for (index, _) in dependencies.iter().enumerate() {
        text.push_str(&format!(
            "export const {name}_use{index} = {name}_dep{index};\n"
        ));
    }
    for line in 0..FILLER_LINES {
        text.push_str(&format!("const filler_{line}: number = {line};\n"));
    }
    text
}

/// `A ↔ B` (a real import cycle), `C → A` (a DAG tail onto the cycle), and `D`
/// (free-standing). Four targets, three strongly-connected components.
fn cyclic_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write(&format!("{DIR}/A.ets"), &module_source("A", &["B"]));
    fixture.write(&format!("{DIR}/B.ets"), &module_source("B", &["A"]));
    fixture.write(&format!("{DIR}/C.ets"), &module_source("C", &["A"]));
    fixture.write(&format!("{DIR}/D.ets"), &module_source("D", &[]));
    fixture
}

/// `W0 → W1 → … → W(n-1) → W0`: one strongly-connected component of `n`
/// targets, which is the widest group the scheduler can ever be asked to
/// parallelise.
fn wide_cycle_fixture(n: usize) -> Fixture {
    let fixture = Fixture::new();
    for index in 0..n {
        let name = format!("W{index}");
        let next = format!("W{}", (index + 1) % n);
        fixture.write(
            &format!("{DIR}/{name}.ets"),
            &module_source(&name, &[next.as_str()]),
        );
    }
    fixture
}

/// `n` targets that import nothing: `n` one-target groups.
fn independent_fixture(n: usize) -> Fixture {
    let fixture = Fixture::new();
    for index in 0..n {
        fixture.write(
            &format!("{DIR}/M{index:04}.ets"),
            &format!("export const value{index} = {index};\n"),
        );
    }
    fixture
}

// ------------------------------------------------------------- assertions

/// The schedule as project-root-relative paths, one entry per group: the form
/// the schedule is documented in, and the form that is stable across fixtures
/// written into different temporary directories.
fn schedule_view(root: &Path, schedule: &[ScheduleGroup]) -> Vec<Vec<String>> {
    schedule
        .iter()
        .map(|group| {
            group
                .targets()
                .iter()
                .map(|path| {
                    path.strip_prefix(root)
                        .unwrap_or(path)
                        .components()
                        .map(|component| component.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("/")
                })
                .collect()
        })
        .collect()
}

fn page(name: &str) -> String {
    format!("{DIR}/{name}")
}

// ------------------------------------------------------------- the schedule

/// The core §13 claim: the check schedule is the module dependency graph's
/// strongly-connected components, restricted to the check targets, emitted
/// dependency-first.
///
/// `A.ets` and `B.ets` import each other — a cycle, which no topological sort
/// can order — so they are **one** group. `C.ets` imports `A.ets`, so its group
/// comes after the cycle's. `D.ets` imports nothing, so it is free; the
/// documented tie-break (the path of the group's first target) puts it last.
#[test]
fn a_module_cycle_is_one_group_and_the_dag_tail_follows_it() {
    let fixture = cyclic_fixture();
    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = session.run();

    assert_eq!(report.targets(), 4, "four files below the source root");
    let schedule = session.schedule();
    let view = schedule_view(fixture.root(), &schedule);
    println!("schedule (group by group): {view:#?}");
    assert_eq!(
        view,
        vec![
            vec![page("A.ets"), page("B.ets")],
            vec![page("C.ets")],
            vec![page("D.ets")],
        ],
        "the cycle is one group, the tail that depends on it follows, and the free \
         target is last by the path tie-break"
    );
    assert!(
        schedule[0].is_cyclic(),
        "A and B import each other, so their group is a real cycle"
    );
    assert!(
        !schedule[1].is_cyclic() && !schedule[2].is_cyclic(),
        "a one-target group whose target imports nothing is acyclic"
    );
    assert_eq!(schedule[0].len(), 2);
    assert!(!schedule[0].is_empty());
}

/// The schedule is a partition of the target set: every enumerated target is in
/// exactly one group, so scheduling never loses or duplicates a target.
#[test]
fn the_schedule_partitions_the_targets() {
    let fixture = cyclic_fixture();
    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    session.run();

    let schedule = session.schedule();
    let mut scheduled: Vec<PathBuf> = schedule
        .iter()
        .flat_map(|group| group.targets().iter().cloned())
        .collect();
    scheduled.sort();
    let mut targets = session.targets().to_vec();
    targets.sort();
    assert_eq!(
        scheduled, targets,
        "the groups are a partition of the check targets"
    );
    for group in &schedule {
        let mut members = group.targets().to_vec();
        let before = members.len();
        members.dedup();
        assert_eq!(before, members.len(), "a group lists no target twice");
        let mut sorted = members.clone();
        sorted.sort();
        assert_eq!(members, sorted, "a group's targets are in path order");
    }
}

/// Determinism, in the three forms that matter: two sessions over one disk, two
/// runs of one session, and two different scheduling bounds.
#[test]
fn the_schedule_is_deterministic_across_sessions_runs_and_bounds() {
    let fixture = cyclic_fixture();
    let view_of = |session: &CheckSession| schedule_view(fixture.root(), &session.schedule());

    let mut first = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    first.run();
    let expected = view_of(&first);

    let mut second = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    second.run();
    assert_eq!(
        view_of(&second),
        expected,
        "two sessions over one disk must plan identically"
    );

    first.run();
    assert_eq!(
        view_of(&first),
        expected,
        "a second run of one session must plan identically"
    );

    for bound in [1usize, 2, 8, 64] {
        let mut bounded = fixture
            .session(CheckProfile::Semantic, LoadBudget::default())
            .with_parallelism(bound);
        bounded.run();
        assert_eq!(
            view_of(&bounded),
            expected,
            "the bound is a resource policy and must not move the schedule (bound {bound})"
        );
    }
}

// ------------------------------------------------------- bounded parallelism

/// A bound of one — and the degenerate `0`, which is read as one — is the
/// serial walk, not a one-wide gate: no worker set is built, so nothing
/// rendezvouses, and the group is still checked in full.
///
/// This is the boundary the scheduler must not turn into a gate: a width of one
/// has nothing to release, and a `joined_workers` above zero here would report a
/// rendezvous the run never needed.
#[test]
fn a_bound_of_one_is_the_serial_walk_and_builds_no_gate() {
    let fixture = wide_cycle_fixture(6);

    for bound in [0usize, 1] {
        let mut session = fixture
            .session(CheckProfile::SyntaxOnly, LoadBudget::default())
            .with_parallelism(bound);
        let report = session.run();
        assert_eq!(
            session.parallelism(),
            1,
            "bound {bound} is read as one target at a time"
        );
        assert_eq!(
            session.schedule().len(),
            1,
            "the six-target cycle is one group"
        );
        assert_eq!(session.schedule()[0].len(), 6);
        assert_eq!(
            session.max_in_flight(),
            1,
            "bound {bound}: one target at a time"
        );
        assert_eq!(
            session.worker_threads(),
            1,
            "bound {bound}: the calling thread checks every target"
        );
        assert_eq!(
            session.joined_workers(),
            0,
            "bound {bound}: there is no worker set, so there is no rendezvous to report"
        );
        assert_eq!(report.checked(), 6, "and every target is still checked");
        assert!(report.unreadable().is_empty());
        assert!(report.is_complete());
        assert_eq!(session.released_groups(), 1);
    }
}

/// The bound is real in both directions: the high-water mark never passes it,
/// and on a group wide enough to be parallelised it *reaches*
/// `min(bound, group size)` rather than sitting at one.
///
/// The fixture's six-target cycle is a single group, so the whole group is
/// parallelisable; a bound of three must therefore be used, not merely
/// permitted. Three observations hold each other up:
///
/// * `worker_threads` counts the workers that checked a target. It is
///   `min(bound, 6)` **structurally** — each worker's first target is its own
///   index, not a draw from the shared queue — so no worker can be starved by a
///   faster sibling whatever the OS does with the threads.
/// * `joined_workers` counts the workers the group's rendezvous released. The
///   gate opens only once the whole set has arrived, and the group's first
///   target is claimed only after that, so it is `min(bound, 6)` by construction
///   and 0 for a build in which the rendezvous does not run (see
///   `the_worker_set_rendezvous_is_observed_and_not_merely_named`).
/// * `max_in_flight` is the high-water mark of the in-flight counter; the gate
///   holds every worker in flight until the set is complete, so it is
///   `min(bound, 6)` too, and the two must agree.
#[test]
fn the_bound_is_never_exceeded_and_is_reached_on_a_wide_cycle_group() {
    let fixture = wide_cycle_fixture(6);

    let mut serial = fixture
        .session(CheckProfile::SyntaxOnly, LoadBudget::default())
        .with_parallelism(1);
    let serial_report = serial.run();
    assert_eq!(
        serial.schedule().len(),
        1,
        "the six-target cycle is one group"
    );
    assert_eq!(serial.schedule()[0].len(), 6);
    assert!(
        serial.schedule()[0].is_cyclic(),
        "the six-target group is a real strongly-connected component, not a chain"
    );
    assert_eq!(
        serial.max_in_flight(),
        1,
        "a bound of one is the serial walk it replaces, and says so"
    );
    assert_eq!(serial.worker_threads(), 1);
    assert_eq!(
        serial.joined_workers(),
        0,
        "a serial group has no worker set to rendezvous"
    );

    for bound in [2usize, 3, 4, 6, 7, 64] {
        let mut session = fixture
            .session(CheckProfile::SyntaxOnly, LoadBudget::default())
            .with_parallelism(bound);
        let report = session.run();
        let width = bound.min(6);
        println!(
            "bound {bound}: max_in_flight {}, worker_threads {}, joined_workers {}",
            session.max_in_flight(),
            session.worker_threads(),
            session.joined_workers()
        );
        assert!(
            session.max_in_flight() <= bound,
            "the high-water mark {} must not pass the configured bound {bound}",
            session.max_in_flight()
        );
        assert!(
            session.worker_threads() <= bound,
            "never more than {bound} workers, whatever the group size"
        );
        assert_eq!(
            session.joined_workers(),
            width,
            "bound {bound}: the whole worker set must rendezvous before the group's first \
             target is claimed, and say so"
        );
        assert!(
            session.max_in_flight() >= session.joined_workers(),
            "the concurrency counter cannot be below the rendezvous width it observed: \
             {} < {}",
            session.max_in_flight(),
            session.joined_workers()
        );
        assert_eq!(
            session.max_in_flight(),
            width,
            "a six-target group must be checked at the configured width, not narrower"
        );
        assert_eq!(
            session.worker_threads(),
            width,
            "bound {bound} must really be used by every worker of the set, and each worker's \
             own first target is what guarantees it"
        );
        assert_eq!(report.checked(), 6);
        assert_eq!(report.diagnostics(), serial_report.diagnostics());
    }

    // A bound wider than the machine is not a promise the scheduler breaks.
    let mut unbounded = fixture
        .session(CheckProfile::SyntaxOnly, LoadBudget::default())
        .with_parallelism(4096);
    unbounded.run();
    assert_eq!(
        unbounded.max_in_flight(),
        6,
        "one group, six targets, no more"
    );
    assert_eq!(unbounded.joined_workers(), 6);
}

/// An explicit bound is clamped to the documented ceiling **before** the run
/// uses it and **before** the session reports it: a caller that asks for a
/// hundred thousand workers must not be told it got them.
///
/// The clamp is part of the contract, not an implementation detail. The
/// scheduling audit's schedprobe table showed `--max-parallel 100000` running a
/// 64-file cycle at 64 in flight while reporting `parallelism = 100000`; the
/// reported number is the one that reaches `--verbose` and the session's own
/// API, so it is exactly the half that must not lie. Each case below pins the
/// report and the measurement together: `parallelism` is the clamped value,
/// and `max_in_flight` both stays under it and really reaches it on the wide
/// cycle group.
#[test]
fn a_bound_above_the_ceiling_is_clamped_before_it_is_reported_or_used() {
    let fixture = wide_cycle_fixture(MAX_PARALLELISM);
    let mut serial = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    serial = serial.with_parallelism(1);
    let serial_report = serial.run();

    for (requested, expected) in [
        (0usize, 1usize),
        (1, 1),
        (2, 2),
        (DEFAULT_PARALLELISM, DEFAULT_PARALLELISM),
        (MAX_PARALLELISM - 1, MAX_PARALLELISM - 1),
        (MAX_PARALLELISM, MAX_PARALLELISM),
        (MAX_PARALLELISM + 1, MAX_PARALLELISM),
        (512, MAX_PARALLELISM),
        (100_000, MAX_PARALLELISM),
        (usize::MAX, MAX_PARALLELISM),
    ] {
        let mut session = fixture
            .session(CheckProfile::SyntaxOnly, LoadBudget::default())
            .with_parallelism(requested);
        let report = session.run();
        assert_eq!(
            session.parallelism(),
            expected,
            "requested bound {requested} must be reported as the clamped {expected}, not \
             as the request"
        );
        assert_eq!(
            session.schedule().len(),
            1,
            "the fixture is one cycle, hence one group"
        );
        assert_eq!(session.schedule()[0].len(), MAX_PARALLELISM);
        assert!(
            session.max_in_flight() <= expected,
            "bound {requested}: max_in_flight {} must not pass the clamped width {expected}",
            session.max_in_flight()
        );
        assert_eq!(
            session.max_in_flight(),
            expected,
            "bound {requested}: a cycle at least as wide as the clamped bound must be checked \
             at that width, not narrower"
        );
        if expected == 1 {
            assert_eq!(
                session.joined_workers(),
                0,
                "a serial group builds no worker set to rendezvous"
            );
            assert_eq!(session.worker_threads(), 1);
        } else {
            assert_eq!(
                session.worker_threads(),
                expected,
                "bound {requested}: the clamped width is the number of workers that checked"
            );
            assert_eq!(
                session.joined_workers(),
                expected,
                "bound {requested}: the whole clamped worker set must rendezvous"
            );
        }
        assert_eq!(
            report.checked(),
            MAX_PARALLELISM,
            "clamping the bound never removes a target from the report"
        );
        assert_eq!(
            report.diagnostics(),
            serial_report.diagnostics(),
            "the bound is a resource policy: the clamped run finds the same diagnostics"
        );
    }
}

/// The rendezvous is a gate rather than a request, and this pin holds the pool
/// to that distinction.
///
/// `max_in_flight` and `worker_threads` alone cannot tell a real worker set
/// from a lucky one: a pool that happens to run the spawned threads together
/// reaches those numbers **without** any rendezvous, so a build whose gate never
/// runs would still satisfy them. `joined_workers` is different in kind — the
/// number is written by the rendezvous itself, so a build in which the gate does
/// not run reports `0` no matter how the OS schedules the threads.
///
/// The gate is also deterministic in a way a bounded spin for the width is not:
/// a spin accepts whatever the machine gives back, which on a loaded host can be
/// fewer workers than the set. A gate that opens only once the whole set has
/// arrived has no such window — the release is caused by the last arrival, not
/// by the scheduler's cooperation — so the assertions below are facts about the
/// pool rather than observations that happen to hold on an idle machine.
#[test]
fn the_worker_set_rendezvous_is_observed_and_not_merely_named() {
    let fixture = wide_cycle_fixture(6);
    for bound in [1usize, 2, 3, 4, 6, 64] {
        let mut session = fixture
            .session(CheckProfile::SyntaxOnly, LoadBudget::default())
            .with_parallelism(bound);
        let report = session.run();
        let width = bound.min(6);
        assert_eq!(report.checked(), 6, "bound {bound}");
        if width == 1 {
            assert_eq!(
                session.joined_workers(),
                0,
                "bound {bound} is the serial walk: there is no worker set to rendezvous"
            );
        } else {
            assert_eq!(
                session.joined_workers(),
                width,
                "bound {bound}: every worker of the set must be released by the rendezvous \
                 with the whole set in flight, before the group's first target is claimed"
            );
            assert!(
                session.worker_threads() >= session.joined_workers(),
                "bound {bound}: a worker cannot rendezvous without checking a target"
            );
        }
    }
}

/// The rendezvous releases the whole set on every repetition, over a fresh
/// session each time: the width is a property of the pool and not a single
/// observation that happened to come out right.
#[test]
fn the_rendezvous_releases_the_whole_worker_set_on_every_repetition() {
    let fixture = wide_cycle_fixture(6);
    for repetition in 0..RENDEZVOUS_REPEATS {
        for bound in [2usize, 3, 6, 64] {
            let mut session = fixture
                .session(CheckProfile::SyntaxOnly, LoadBudget::default())
                .with_parallelism(bound);
            let report = session.run();
            let width = bound.min(6);
            assert_eq!(
                session.joined_workers(),
                width,
                "repetition {repetition}, bound {bound}: the whole worker set must be released \
                 by the rendezvous before the group's first target is claimed"
            );
            assert_eq!(
                session.max_in_flight(),
                width,
                "repetition {repetition}, bound {bound}"
            );
            assert_eq!(report.checked(), 6);
            assert!(report.unreadable().is_empty());
        }
    }
}

/// A group at least as wide as its worker set checks every target exactly once:
/// `checked == targets` and no target is unreadable.
///
/// This is the output-side observation of the claim assignment. A worker set
/// wider than its group, or a first slice that is not the worker's own index,
/// would leave tickets unclaimed — and every unclaimed ticket is reported as an
/// unreadable target, which is exactly what this pin refuses.
#[test]
fn a_group_at_least_as_wide_as_the_set_checks_every_target_once() {
    let fixture = wide_cycle_fixture(6);
    for bound in [1usize, 2, 3, 4, 5, 6, 64] {
        let mut session = fixture
            .session(CheckProfile::Semantic, LoadBudget::default())
            .with_parallelism(bound);
        let report = session.run();
        assert_eq!(report.targets(), 6, "bound {bound}");
        assert_eq!(
            report.checked(),
            report.targets(),
            "bound {bound}: every target of the group must be claimed exactly once"
        );
        assert!(
            report.unreadable().is_empty(),
            "bound {bound}: an unclaimed ticket is reported as unreadable: {:?}",
            report.unreadable()
        );
        assert_eq!(
            session.peak_group_targets(),
            6,
            "bound {bound}: one group holds six answers"
        );
    }
}

/// More workers than targets across groups of two different widths: each
/// group's worker set is capped by that group's size, each group rendezvouses on
/// its own, and `joined_workers()` is the widest group's width — never the sum
/// and never more than the bound — while the run terminates.
#[test]
fn no_group_deadlocks_when_the_bound_exceeds_its_size() {
    let fixture = cyclic_fixture();
    let expected = vec![
        vec![page("A.ets"), page("B.ets")],
        vec![page("C.ets")],
        vec![page("D.ets")],
    ];

    for bound in [2usize, 3, 8, 4096] {
        let mut session = fixture
            .session(CheckProfile::SyntaxOnly, LoadBudget::default())
            .with_parallelism(bound);
        let report = session.run();
        assert_eq!(report.targets(), 4, "bound {bound}");
        assert_eq!(report.checked(), 4, "bound {bound}");
        assert!(report.unreadable().is_empty());
        assert_eq!(
            schedule_view(fixture.root(), &session.schedule()),
            expected,
            "bound {bound}: the cycle is one group and the free target is last"
        );
        assert_eq!(
            session.joined_workers(),
            2,
            "bound {bound}: the widest parallel group has two targets, whatever the bound"
        );
        assert_eq!(
            session.max_in_flight(),
            2,
            "bound {bound}: the concurrency is capped by the widest group"
        );
        assert_eq!(session.worker_threads(), 2, "bound {bound}");
        assert_eq!(
            session.released_groups(),
            3,
            "bound {bound}: one workspace per group, released"
        );
        assert_eq!(report.diagnostics().len(), 0, "the fixture is clean");
    }

    // A one-target group has no worker set at all, even when the bound is wide.
    let single = Fixture::new();
    single.write(&format!("{DIR}/Solo.ets"), "export const value = 1;\n");
    let mut session = single
        .session(CheckProfile::SyntaxOnly, LoadBudget::default())
        .with_parallelism(64);
    let report = session.run();
    assert_eq!(report.checked(), 1);
    assert_eq!(
        session.joined_workers(),
        0,
        "a serial group does not rendezvous"
    );
    assert_eq!(session.max_in_flight(), 1);
    assert_eq!(session.released_groups(), 1);
}

// ------------------------------------------------------- byte-identical output

/// The bound is a resource policy and never an answer: the serial walk and the
/// wide walk produce the same report, and every rendering of it is identical
/// byte for byte.
#[test]
fn the_report_is_byte_identical_under_every_bound() {
    let fixture = cyclic_fixture();
    // Damage every target — while keeping the dependency graph intact, so the
    // report really does draw its diagnostics from three different groups —
    // because the group order can then be seen if it ever leaks into the
    // report.
    for (name, dependencies) in [
        ("A", vec!["B"]),
        ("B", vec!["A"]),
        ("C", vec!["A"]),
        ("D", vec![]),
    ] {
        fixture.write(
            &format!("{DIR}/{name}.ets"),
            &format!(
                "const broken: number = ;\n{}",
                module_source(name, &dependencies)
            ),
        );
    }

    let mut reports: Vec<CheckReport> = Vec::new();
    let mut renders: Vec<Vec<String>> = Vec::new();
    for bound in [1usize, 2, 3, 8] {
        let mut session = fixture
            .session(CheckProfile::SyntaxOnly, LoadBudget::default())
            .with_parallelism(bound);
        let report = session.run();
        assert_eq!(report.checked(), 4);
        assert_eq!(report.diagnostics().len(), 4, "one error per damaged file");
        renders.push(
            [Format::Human, Format::Short, Format::Json]
                .into_iter()
                .map(|format| render(&report, format))
                .collect(),
        );
        reports.push(report);
    }
    assert!(
        reports.windows(2).all(|pair| pair[0] == pair[1]),
        "the bound must not reach the report: {reports:#?}"
    );
    assert!(
        renders.windows(2).all(|pair| pair[0] == pair[1]),
        "the bound must not reach any rendering"
    );
    let paths: Vec<&str> = reports[0]
        .diagnostics()
        .iter()
        .map(|diagnostic| diagnostic.path.as_str())
        .collect();
    assert_eq!(
        paths,
        [page("A.ets"), page("B.ets"), page("C.ets"), page("D.ets")],
        "the report is in target order (path), whatever order the groups ran in"
    );
}

/// The process-level half of the same claim: the binary's stdout **and** stderr
/// are byte-identical across two runs, two working directories and two bounds.
#[test]
fn the_cli_is_byte_identical_across_two_working_directories_and_every_bound() {
    let fixture = cyclic_fixture();
    let elsewhere = tempfile::tempdir().expect("second working directory");

    let run = |bound: &str, cwd: &Path| -> (String, String, i32) {
        let output = fixture
            .cli()
            .current_dir(cwd)
            .args(["--format", "human", "--max-parallel", bound])
            .output()
            .expect("run arkts_check");
        (stdout(&output), stderr(&output), exit_code(&output))
    };

    let at_root = run("4", fixture.root());
    assert_eq!(
        at_root.2, 0,
        "the fixture is clean, so the run is complete and clean"
    );
    assert_eq!(at_root.0, "", "a clean project renders nothing on stdout");

    let cases = [
        ("4", fixture.root()),
        ("4", elsewhere.path()),
        ("1", fixture.root()),
        ("1", elsewhere.path()),
        ("64", elsewhere.path()),
    ];
    for (bound, cwd) in cases {
        let observed = run(bound, cwd);
        assert_eq!(
            observed,
            at_root,
            "bound {bound} from {} must be byte-identical to the first run",
            cwd.display()
        );
    }
}

// ------------------------------------------------------------- state release

/// One workspace per group, opened when the group starts and dropped when it
/// completes, and the largest number of per-target answers held at once is the
/// largest *group* — never the project.
#[test]
fn a_group_workspace_is_released_once_per_group() {
    let fixture = cyclic_fixture();
    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = session.run();

    let groups = session.schedule().len();
    assert_eq!(groups, 3, "the fixture plans as [A, B], [C], [D]");
    assert_eq!(
        session.released_groups(),
        groups,
        "every group's workspace must be released when the group completes"
    );
    assert_eq!(
        session.peak_group_targets(),
        2,
        "the widest group holds two targets, and no workspace ever holds more"
    );
    assert!(
        session.peak_group_targets() < report.targets(),
        "the run never holds the whole project's answers at once: {} of {}",
        session.peak_group_targets(),
        report.targets()
    );
    assert!(report.is_complete());
}

/// Planning reads the module graph in chunks and drops each chunk's graph, so
/// the project's CST is never resident in full even while dependencies are
/// being read.
#[test]
fn planning_holds_at_most_one_chunk_of_modules_at_once() {
    let count = PLANNING_CHUNK_TARGETS + 8;
    let fixture = independent_fixture(count);
    let mut session = fixture.session(CheckProfile::SyntaxOnly, LoadBudget::default());
    let report = session.run();

    assert_eq!(report.targets(), count);
    assert_eq!(report.checked(), count);
    assert_eq!(
        session.planning_chunks(),
        2,
        "{count} targets at {PLANNING_CHUNK_TARGETS} per chunk is two chunks"
    );
    assert_eq!(
        session.peak_planning_modules(),
        PLANNING_CHUNK_TARGETS,
        "one chunk of modules is the most planning ever holds, whatever the project size"
    );
    assert!(
        session.peak_planning_modules() < report.targets(),
        "planning must not hold the whole project"
    );
    // The planning boundary's own read count. `session.provider_reads()` is
    // structurally zero — it re-snapshots, and a fresh snapshot has a fresh
    // read memo — so it cannot fail however much planning reads; this one is
    // captured on the snapshot the run planned on.
    assert_eq!(
        session.planning_provider_reads(),
        0,
        "planning reads the snapshot's frozen inputs, never the provider"
    );
    assert_eq!(
        session.schedule().len(),
        count,
        "independent targets are one group each"
    );
    assert!(session.schedule().iter().all(|group| group.len() == 1));
    let expected: Vec<Vec<String>> = (0..count)
        .map(|index| vec![page(&format!("M{index:04}.ets"))])
        .collect();
    assert_eq!(
        schedule_view(fixture.root(), &session.schedule()),
        expected,
        "mutually independent groups are emitted in path order — the documented tie-break, \
         and the case a hash map's iteration order would break"
    );
}

/// A load that published nothing has nothing to plan from: no module graph is
/// built (so planning performs no read of its own), and the schedule degrades
/// to the flat, deterministic path order the report is assembled in anyway.
#[test]
fn a_load_that_published_nothing_plans_nothing_and_reads_nothing() {
    let fixture = cyclic_fixture();
    let budget = LoadBudget {
        max_files: 0,
        ..LoadBudget::default()
    };
    let mut session = fixture.session(CheckProfile::SyntaxOnly, budget);
    let report = session.run();

    assert!(report.truncated(), "max_files 0 truncates the load");
    assert_eq!(report.checked(), 0);
    assert_eq!(report.unreadable().len(), 4);
    assert_eq!(
        session.planning_chunks(),
        0,
        "with nothing published there is no graph to read"
    );
    assert_eq!(session.peak_planning_modules(), 0);
    // "Planning must not reach the provider" is held up causally here: it ran
    // no imports-only read at all, so there was nothing for it to read (and the
    // planning-boundary counter confirms it, where `provider_reads()` — a fresh
    // snapshot per call — cannot).
    assert_eq!(
        session.planning_stat(QueryKind::ModuleImports),
        QueryStat::ZERO,
        "with nothing published there is no imports-only read either"
    );
    assert_eq!(
        session.planning_provider_reads(),
        0,
        "planning must not reach the provider behind a load that published nothing"
    );
    let view = schedule_view(fixture.root(), &session.schedule());
    assert_eq!(
        view,
        vec![
            vec![page("A.ets")],
            vec![page("B.ets")],
            vec![page("C.ets")],
            vec![page("D.ets")],
        ],
        "an unplannable load schedules every target as its own group, in path order"
    );
    assert_eq!(session.released_groups(), 4);
}
