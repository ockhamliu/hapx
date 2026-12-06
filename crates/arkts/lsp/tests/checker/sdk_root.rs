//! The SDK environment as the checker sees it: SDK-root shapes, availability,
//! and the API-gate term.
//!
//! A DevEco SDK can be passed to `--sdk-root` at either of two levels:
//!
//! * **The platform directory** — `…/sdk/default`, which holds `openharmony/`,
//!   `hms/` and `sdk-pkg.json` directly. Its declarations are indexed, but the
//!   `compileSdkLevel` lives at `<root>/sdk-pkg.json`, so a model that only
//!   looks for `<root>/*/sdk-pkg.json` reads no level and the API-gated 7011
//!   family stays silent: a project with a bare `struct` then exits 0 looking
//!   clean.
//! * **The SDK root that contains it** — `…/sdk`, whose only child is the
//!   platform directory. A subroot ladder that knows only the direct shapes
//!   indexes **zero** packages: every `@ohos.*` import of a clean project earns
//!   a fabricated 4001 and exit 1, while the API level is still found one level
//!   down.
//!
//! `is_available()` must mean "packages were indexed", not "the path exists":
//! otherwise a root that declares no package at all prints no warning, and
//! `--sdk-root <empty directory>` reports a clean project.
//!
//! What this file pins, in both directions:
//!
//! * both root shapes index the same packages **and** the same API level, and
//!   the candidate order is deterministic (the direct shape wins, nothing below
//!   the second level is read);
//! * `is_available()` means "packages were indexed", and `root_is_dir()`
//!   separates the two reasons a model can be empty;
//! * the CLI names that reason on stderr;
//! * an indexed SDK whose API level is unreadable makes a run that reaches an
//!   API-gated rule **incomplete** (exit 3, `apiGate: "unknown-level"`), while
//!   the same environment under a profile that reaches no such rule stays
//!   complete (exit 0) with a warning — the term is not a blanket exit 3. An
//!   absent SDK (no package at all) is announced on stderr and leaves the exit
//!   code alone, which is the `environment unknown` contract. Each direction of
//!   that boundary has its own pin, so a broken term fails one direction
//!   without hiding the other.
//!
//! Everything here is hermetic: temporary projects and temporary SDK trees on
//! this machine only, no user directory and no network. The CLI cases execute
//! the built `arkts_check` binary (`CARGO_BIN_EXE_arkts_check`); the model cases
//! drive [`arkts_lsp::resolution::SdkModel`] directly.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use arkts_lsp::analysis::check::CheckProfile;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::check::{ApiGate, CheckSession, Stage};
use arkts_lsp::resolution::SdkModel;
use arkts_lsp_test_support::cli::exit_code;
use arkts_lsp_test_support::cli::json_report;
use arkts_lsp_test_support::cli::stderr;
use arkts_lsp_test_support::cli::stdout;

// ---------------------------------------------------------------- project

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

/// `entry/oh_modules/.ohpm/lock.json5`: the dependency lock a project without
/// installed packages still carries (its absence is a soft project warning).
const LOCK_FILE: &str = r#"{
  "packages": {}
}
"#;

/// The main page of the fixture project.
const MAIN: &str = "entry/src/main/ets/pages/Index.ets";

/// A clean ArkUI page: decorated, so the API-gated `struct-missing-decorator`
/// rules (7011/7014) have nothing to say about it at any API level.
const CLEAN_MAIN: &str = "@Entry\n@Component\nstruct Index {\n  build() {\n  }\n}\n";

/// A page that violates the API-gated rule family: a bare `struct` is reported
/// as 7011 (error) at API 12+ and as 7014 (error) below it, always beside the
/// API-independent 7003 warning.
const BARE_STRUCT_MAIN: &str = "struct Index {\n  build() {\n  }\n}\n";

/// A struct whose decorator is outside the level's accept list: the API-gated
/// 7013 (warning) joins 7011 and 7003 at API 12+.
const UNKNOWN_DECORATOR_MAIN: &str = "@Unknown\nstruct Index {\n  build() {\n  }\n}\n";

/// A non-ArkTS source: the ArkUI stage's own language gate never lets it
/// receive an API-gated rule, whatever the profile or the API level.
const PLAIN_TS_MAIN: &str = "export const value: number = 1;\n";

/// A clean page that imports one SDK package with no project dependency.
const SDK_IMPORTING_MAIN: &str = "import example from '@ohos.example';\n\
                                  export const value: number = example ? 1 : 0;\n";

/// A syntax error, so a run that has nothing else to report still renders its
/// JSON document.
const BROKEN_MAIN: &str = "const broken: number = ;\n";

/// The declaration name the generated SDK trees carry.
const SDK_API: &str = "@ohos.example.d.ts";

// ------------------------------------------------------------- SDK fixture

/// A temporary SDK tree. `default/` is the platform directory of the installed
/// DevEco layout, so one tree can be passed as either shape.
struct Sdk {
    dir: tempfile::TempDir,
}

impl Sdk {
    fn new() -> Sdk {
        Sdk {
            dir: tempfile::tempdir().expect("sdk tempdir"),
        }
    }

    /// The SDK root: the shape whose child is the platform directory.
    fn root(&self) -> &Path {
        self.dir.path()
    }

    /// The platform directory: `<root>/default`.
    fn platform_dir(&self) -> PathBuf {
        self.root().join("default")
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture directory");
        }
        std::fs::write(&path, text).expect("write fixture file");
    }

    /// One `@ohos.*` declaration below `base` (`""` = directly below the root).
    fn declarations(&self, base: &str) {
        let prefix = if base.is_empty() {
            String::new()
        } else {
            format!("{base}/")
        };
        self.write(
            &format!("{prefix}openharmony/ets/api/{SDK_API}"),
            "declare const example: number;\n",
        );
    }

    /// The installed layout: declarations and metadata inside the platform
    /// directory, nothing at the root.
    fn installed(api_version: &str, platform_version: &str) -> Sdk {
        let sdk = Sdk::new();
        sdk.declarations("default");
        sdk.write(
            "default/sdk-pkg.json",
            &sdk_pkg(api_version, platform_version),
        );
        sdk
    }

    /// An SDK whose declarations are one level below the root and whose
    /// metadata is nowhere: packages resolve, the API level does not.
    fn without_metadata() -> Sdk {
        let sdk = Sdk::new();
        sdk.declarations("default");
        sdk
    }
}

/// One `sdk-pkg.json` document, in the schema the installed SDK uses.
fn sdk_pkg(api_version: &str, platform_version: &str) -> String {
    format!(
        "{{\"meta\":{{\"version\":\"1.0.0\"}},\"data\":\
         {{\"apiVersion\":\"{api_version}\",\"platformVersion\":\"{platform_version}\"}}}}"
    )
}

// ---------------------------------------------------------------- fixtures

/// A temporary HarmonyOS project that discovery accepts without a single soft
/// issue, so anything on stderr in these tests is about the SDK.
struct Fixture {
    project: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        let fixture = Fixture {
            project: tempfile::tempdir().expect("project tempdir"),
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

    fn write(&self, rel: &str, text: &str) {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture directory");
        }
        std::fs::write(&path, text).expect("write fixture file");
    }

    fn session(&self, sdk_root: &Path, profile: CheckProfile) -> CheckSession {
        CheckSession::new(self.root(), sdk_root, profile, LoadBudget::default())
            .expect("the fixture must be a discoverable project")
    }

    /// The checker binary cargo built for this test.
    ///
    /// The path is resolved at **compile time** (`env!`), which is where cargo
    /// provides it for an integration test of a package with that binary target;
    /// a runtime `env::var_os` lookup would depend on how the test binary was
    /// invoked and could report a missing binary that cargo did build.
    fn checker_binary() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_arkts_check"))
    }

    /// Run the checker with an explicit SDK root and `args`; stdout and stderr
    /// are captured, stdout is never merged into stderr.
    fn run(&self, sdk_root: &Path, args: &[&str]) -> Output {
        let mut command = Command::new(Fixture::checker_binary());
        command
            .arg("--project-root")
            .arg(self.root())
            .arg("--sdk-root")
            .arg(sdk_root)
            .current_dir(self.root())
            .args(args);
        command.output().expect("run arkts_check")
    }
}

// divergence: same signature as arkts_lsp_test_support::answers::codes, but the body means something the shared one must not.
/// The diagnostic codes of a session run, in report order.
fn codes(session: &mut CheckSession) -> Vec<u32> {
    session
        .run()
        .diagnostics()
        .iter()
        .map(|diagnostic| diagnostic.code_number())
        .collect()
}

// ------------------------------------------------------------- the two SDK-root shapes

/// The core pin: one installed SDK tree, passed at either level, indexes the
/// same declarations and reads the same API level.
///
/// The failure modes the pin survives: a model that knows only the direct
/// shapes indexes nothing below `<root>` (so every `@ohos.*` import earns a
/// fabricated 4001 and a clean project exits 1), and a model that reads the
/// level only below a child directory leaves `--sdk-root <root>/default`
/// without a level (so the 7011 family stays silent and a broken project exits
/// 0). Neither number is a detail a caller can work around, which is why both
/// shapes are pinned from the model up and from the CLI down.
#[test]
fn both_sdk_root_shapes_index_the_same_packages_and_api_level() {
    let sdk = Sdk::installed("26", "26.0.0");

    // Fixture guard: no direct shape exists below the SDK root, so a
    // root-side model can only have found the declarations through the
    // child-directory level.
    for shape in ["openharmony/ets", "harmonyos/ets", "ets", "openharmony"] {
        assert!(
            !sdk.root().join(shape).is_dir(),
            "fixture guard: `{shape}` must not exist directly below the SDK root, or the \
             child-directory search would not be the thing under test"
        );
    }

    let platform = SdkModel::new(sdk.platform_dir());
    let root = SdkModel::new(sdk.root().to_path_buf());

    assert_eq!(platform.packages(), vec!["@ohos.example"]);
    assert_eq!(root.packages(), vec!["@ohos.example"]);
    assert_eq!(platform.compile_sdk_level(), Some(26));
    assert_eq!(root.compile_sdk_level(), Some(26));

    let declaration = sdk
        .platform_dir()
        .join(format!("openharmony/ets/api/{SDK_API}"));
    assert_eq!(
        platform.resolve_package("@ohos.example"),
        Some(&declaration),
        "the platform shape indexes its own declaration tree"
    );
    assert_eq!(
        root.resolve_package("@ohos.example"),
        platform.resolve_package("@ohos.example"),
        "the two shapes must resolve the same declaration file, not merely the same package name"
    );

    assert!(platform.is_available() && root.is_available());
    assert!(platform.root_is_dir() && root.root_is_dir());
}

/// The candidate order is deterministic and documented: the direct shapes are
/// tried before any child directory, children are tried in name order, and
/// nothing below that second level is read.
#[test]
fn the_direct_shape_wins_and_nothing_below_the_second_level_is_read() {
    let sdk = Sdk::new();
    // The direct shape, a child-directory shape, and a shape two levels down.
    sdk.declarations("");
    sdk.declarations("default");
    sdk.declarations("a/b");

    let model = SdkModel::new(sdk.root().to_path_buf());
    assert_eq!(
        model.packages(),
        vec!["@ohos.example"],
        "the direct shape wins, and a third level is never read"
    );
    assert_eq!(
        model.resolve_package("@ohos.example"),
        Some(&sdk.root().join("openharmony/ets/api/@ohos.example.d.ts")),
        "the winning declaration is the direct shape's"
    );

    // With the direct shape absent, the child directory is used — and children
    // are searched in name order, so `a` wins over `default`.
    let child = Sdk::new();
    child.declarations("default");
    child.declarations("a");
    let model = SdkModel::new(child.root().to_path_buf());
    assert_eq!(
        model.resolve_package("@ohos.example"),
        Some(
            &child
                .root()
                .join("a/openharmony/ets/api/@ohos.example.d.ts")
        ),
        "children are searched in name order"
    );
}

/// The API level is read from both places the two shapes put it, and from
/// nowhere deeper.
#[test]
fn the_api_level_is_read_from_the_root_or_from_one_child_directory() {
    // `<root>/sdk-pkg.json`: the platform-directory shape.
    let platform = Sdk::new();
    platform.declarations("default");
    platform.write("sdk-pkg.json", &sdk_pkg("26", "26.0.0"));
    assert_eq!(
        SdkModel::new(platform.root().to_path_buf()).compile_sdk_level(),
        Some(26)
    );

    // `<root>/default/sdk-pkg.json`: the SDK-root shape.
    let nested = Sdk::new();
    nested.declarations("default");
    nested.write("default/sdk-pkg.json", &sdk_pkg("12", "5.0.0"));
    assert_eq!(
        SdkModel::new(nested.root().to_path_buf()).compile_sdk_level(),
        Some(12)
    );

    // Declarations at the direct shape and the metadata one child down: the two
    // reads are independent, so the level is still found.
    let direct = Sdk::new();
    direct.declarations("");
    direct.write("default/sdk-pkg.json", &sdk_pkg("12", "5.0.0"));
    let model = SdkModel::new(direct.root().to_path_buf());
    assert_eq!(model.packages(), vec!["@ohos.example"]);
    assert_eq!(
        model.compile_sdk_level(),
        Some(12),
        "the level comes from `<root>/<child>/sdk-pkg.json` even when the declarations are not \
         below that child"
    );

    // A modern (`apiVersion >= 26`) entry keeps its bare platform version.
    let modern = Sdk::new();
    modern.declarations("");
    modern.write("default/sdk-pkg.json", &sdk_pkg("26", "26.0.0"));
    assert_eq!(
        SdkModel::new(modern.root().to_path_buf()).compile_sdk_level(),
        Some(26)
    );

    // Both present: the highest `apiVersion` wins, whatever the order.
    let both = Sdk::new();
    both.declarations("default");
    both.write("sdk-pkg.json", &sdk_pkg("12", "5.0.0"));
    both.write("default/sdk-pkg.json", &sdk_pkg("26", "26.0.0"));
    assert_eq!(
        SdkModel::new(both.root().to_path_buf()).compile_sdk_level(),
        Some(26)
    );

    // A grandchild's metadata is not read: the search stops after one level.
    let deep = Sdk::new();
    deep.declarations("default");
    deep.write("a/b/sdk-pkg.json", &sdk_pkg("26", "26.0.0"));
    assert_eq!(
        SdkModel::new(deep.root().to_path_buf()).compile_sdk_level(),
        None
    );
}

/// Both shapes run the API-gated rules end to end: the bare `struct` is 7011
/// beside 7003 under either spelling of the same installation, and the SDK's
/// declarations resolve so a clean page that imports one has no 4001.
#[test]
fn both_shapes_resolve_sdk_imports_and_run_the_api_gated_rules() {
    let sdk = Sdk::installed("26", "26.0.0");
    for (shape, sdk_root) in [
        ("platform directory", sdk.platform_dir()),
        ("SDK root", sdk.root().to_path_buf()),
    ] {
        let fixture = Fixture::new();
        fixture.write(MAIN, BARE_STRUCT_MAIN);
        let mut session = fixture.session(&sdk_root, CheckProfile::Full);
        assert_eq!(
            codes(&mut session),
            vec![7003, 7011],
            "{shape}: the API-gated 7011 family must run against the SDK's API level"
        );

        let clean = Fixture::new();
        clean.write(MAIN, SDK_IMPORTING_MAIN);
        let output = clean.run(&sdk_root, &["--profile", "full"]);
        assert_eq!(
            exit_code(&output),
            0,
            "{shape}: an SDK import must resolve against the indexed SDK\nstderr: {}",
            stderr(&output)
        );
        assert_eq!(stdout(&output), "", "{shape}: nothing to report");
        assert_eq!(stderr(&output), "", "{shape}: a readable SDK wraps nothing");
    }
}

// ------------------------------------------------------------------- availability

/// `is_available()` means "packages were indexed", not "the root exists", and
/// `root_is_dir()` tells the two empty reasons apart.
#[test]
fn an_sdk_root_that_declares_no_package_is_not_available() {
    let empty = tempfile::tempdir().expect("empty SDK root");
    let empty_model = SdkModel::new(empty.path().to_path_buf());
    assert!(
        !empty_model.is_available(),
        "a directory that declares no package is not an available SDK"
    );
    assert!(
        empty_model.root_is_dir(),
        "but it is a directory, and the CLI must say so"
    );
    assert!(empty_model.packages().is_empty());
    assert!(
        !empty_model.identity().is_empty(),
        "identity keeps its own semantics: it is the root's name plus the package digest"
    );

    // A root that is not a directory at all is the other reason, and a path that
    // is a file is that same reason.
    let missing = SdkModel::new(empty.path().join("no-sdk"));
    assert!(!missing.is_available());
    assert!(!missing.root_is_dir());
    assert_eq!(missing.identity(), "");

    let file = empty.path().join("sdk-is-a-file.json");
    std::fs::write(&file, "{}\n").expect("write the file-shaped SDK root");
    let file_model = SdkModel::new(file);
    assert!(!file_model.is_available());
    assert!(!file_model.root_is_dir());

    // A directory that *has* an accepted subroot but no declaration below it is
    // the same verdict as the empty directory: nothing was indexed, but it is
    // still a directory.
    let subroot_only = tempfile::tempdir().expect("subroot-only SDK");
    std::fs::create_dir_all(subroot_only.path().join("default/openharmony/ets/kits"))
        .expect("create subroot");
    let subroot_model = SdkModel::new(subroot_only.path().to_path_buf());
    assert!(!subroot_model.is_available());
    assert!(subroot_model.root_is_dir());

    // The "unknown environment" value is empty in both senses.
    assert!(!SdkModel::empty().is_available());
    assert!(!SdkModel::empty().root_is_dir());

    // And an installed tree is available, from either shape.
    let sdk = Sdk::installed("26", "26.0.0");
    assert!(SdkModel::new(sdk.platform_dir()).is_available());
    assert!(SdkModel::new(sdk.root().to_path_buf()).is_available());
}

/// The CLI names the reason the model is empty, and distinguishes the two:
/// "not a directory" is not "a directory that declares no package".
#[test]
fn the_cli_names_the_reason_the_sdk_model_is_empty() {
    let fixture = Fixture::new();
    fixture.write(MAIN, CLEAN_MAIN);

    let empty = tempfile::tempdir().expect("empty SDK root");
    let output = fixture.run(empty.path(), &[]);
    assert_eq!(exit_code(&output), 0);
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        format!(
            "arkts-check: warning: SDK root {} is a directory but declares no SDK package \
             (tried {{openharmony,harmonyos}}/ets and ets below it, and below each child \
             directory); no SDK package was indexed and the API-gated rules stay silent\n",
            empty.path().display()
        ),
        "the announced reason must name the case, not claim a missing directory"
    );

    let missing = fixture.root().join("no-sdk");
    let output = fixture.run(&missing, &[]);
    assert_eq!(exit_code(&output), 0);
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        format!(
            "arkts-check: warning: SDK root {} is not a directory; no SDK package was \
             indexed and the API-gated rules stay silent\n",
            missing.display()
        )
    );

    // A path that is a file is the same "not a directory" reason.
    let file = fixture.root().join("sdk-is-a-file.json");
    std::fs::write(&file, "{}\n").expect("write the file-shaped SDK root");
    let output = fixture.run(&file, &["--profile", "full"]);
    assert_eq!(exit_code(&output), 0, "an absent SDK is not incompleteness");
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        format!(
            "arkts-check: warning: SDK root {} is not a directory; no SDK package was \
             indexed and the API-gated rules stay silent\n",
            file.display()
        ),
        "the other reason is a different sentence"
    );

    // A directory with an accepted subroot but no declaration below it is still
    // "a directory that declares no SDK package", never "not a directory".
    let subroot_only = tempfile::tempdir().expect("subroot-only SDK");
    std::fs::create_dir_all(subroot_only.path().join("default/openharmony/ets/api"))
        .expect("create subroot");
    let output = fixture.run(subroot_only.path(), &["--profile", "full"]);
    assert_eq!(exit_code(&output), 0, "an empty SDK is not incompleteness");
    assert!(
        stderr(&output).contains("is a directory but declares no SDK package"),
        "a readable directory is never reported as absent: {}",
        stderr(&output)
    );

    // An SDK that declares a package earns no warning at all.
    let sdk = Sdk::installed("26", "26.0.0");
    let output = fixture.run(&sdk.platform_dir(), &[]);
    assert_eq!(exit_code(&output), 0);
    assert_eq!(stderr(&output), "");
}

// ------------------------------------------- unknown API level is not silent

/// The profile predicate the incompleteness term is bound to: the API-gated
/// 7011/7013/7014 family lives in [`Stage::ArkUi`], and only `full` reaches
/// that stage — so only `full` can be silenced by an unreadable API level.
#[test]
fn only_the_full_profile_reaches_the_api_gated_rules() {
    assert!(!CheckProfile::SyntaxOnly.reaches_api_gated_rules());
    assert!(!CheckProfile::Semantic.reaches_api_gated_rules());
    assert!(CheckProfile::Full.reaches_api_gated_rules());
    for profile in [
        CheckProfile::SyntaxOnly,
        CheckProfile::Semantic,
        CheckProfile::Full,
    ] {
        assert_eq!(
            profile.reaches_api_gated_rules(),
            profile.includes(Stage::ArkUi),
            "{} must gate on the ArkUI stage and nothing else",
            arkts_lsp::check::render::profile_name(profile)
        );
        assert_eq!(
            profile.includes(Stage::ArkUi),
            profile == CheckProfile::Full,
            "{}: only `full` includes the ArkUI stage",
            arkts_lsp::check::render::profile_name(profile)
        );
    }
}

/// The profile predicate is bound to the rules that really run, not to itself:
/// 7011/7013 appear exactly under the profiles whose
/// `reaches_api_gated_rules()` is true, and never while the level is unknown.
///
/// This is the observable counterpart of
/// [`only_the_full_profile_reaches_the_api_gated_rules`], which compares two
/// library predicates; here the same question is asked of the diagnostics a
/// project actually receives.
#[test]
fn the_api_gate_predicate_matches_the_rules_that_run() {
    let known = Sdk::installed("26", "26.0.0");
    let unknown = Sdk::without_metadata();

    for (profile, expected) in [
        (CheckProfile::SyntaxOnly, Vec::<u32>::new()),
        (CheckProfile::Semantic, Vec::new()),
        (CheckProfile::Full, vec![7003, 7011]),
    ] {
        let fixture = Fixture::new();
        fixture.write(MAIN, BARE_STRUCT_MAIN);
        let mut session = fixture.session(&known.platform_dir(), profile);
        assert_eq!(
            codes(&mut session),
            expected,
            "{}: the gated codes must run exactly where reaches_api_gated_rules() is true",
            arkts_lsp::check::render::profile_name(profile)
        );
        assert_eq!(
            !expected.is_empty(),
            profile.reaches_api_gated_rules(),
            "the observable rule output and the predicate must agree"
        );
    }

    // The second gated rule (7013) joins the first at API 12+, under the same
    // profile only.
    let weird = Fixture::new();
    weird.write(MAIN, UNKNOWN_DECORATOR_MAIN);
    let mut full = weird.session(&known.platform_dir(), CheckProfile::Full);
    assert_eq!(codes(&mut full), vec![7013, 7003, 7011]);
    let mut semantic = weird.session(&known.platform_dir(), CheckProfile::Semantic);
    assert_eq!(codes(&mut semantic), Vec::<u32>::new());

    // Unknown level: the gated codes are absent under every profile (the
    // API-independent 7003 still fires under `full`), and the report is
    // incomplete only where a gated rule was reachable.
    for (profile, expected, complete) in [
        (CheckProfile::SyntaxOnly, Vec::<u32>::new(), true),
        (CheckProfile::Semantic, Vec::new(), true),
        (CheckProfile::Full, vec![7003], false),
    ] {
        let fixture = Fixture::new();
        fixture.write(MAIN, BARE_STRUCT_MAIN);
        let mut session = fixture.session(unknown.root(), profile);
        let report = session.run();
        let observed: Vec<u32> = report
            .diagnostics()
            .iter()
            .map(|diagnostic| diagnostic.code_number())
            .collect();
        assert_eq!(
            observed,
            expected,
            "unknown level, {} profile",
            arkts_lsp::check::render::profile_name(profile)
        );
        assert!(
            !observed
                .iter()
                .any(|code| matches!(code, 7011 | 7013 | 7014)),
            "no API-gated code may be invented while the level is unknown"
        );
        assert_eq!(
            report.is_complete(),
            complete,
            "{}: completeness must follow the profile's reach, not the SDK's emptiness",
            arkts_lsp::check::render::profile_name(profile)
        );
        assert_eq!(
            report.api_gate(),
            if profile.reaches_api_gated_rules() {
                ApiGate::UnknownLevel
            } else {
                ApiGate::NotRequired
            }
        );
    }
}

/// An SDK that indexes packages but declares no readable API level cannot be
/// silently ignored by a profile that reaches an API-gated rule: the report is
/// incomplete (exit 3, `apiGate: "unknown-level"`), and the reason is on
/// stderr.
///
/// The term is not a blanket exit 3: the very same SDK under `semantic` (which
/// reaches no API-gated rule) stays complete with exit 0, and an SDK that
/// declares no package at all is the "environment unknown" state, announced on
/// stderr, which also leaves the exit code alone.
#[test]
fn an_indexed_sdk_without_an_api_level_is_incomplete_only_where_it_matters() {
    let sdk = Sdk::without_metadata();

    // `full` reaches the API-gated RuleUi family: incomplete, exit 3.
    let fixture = Fixture::new();
    fixture.write(MAIN, CLEAN_MAIN);
    let mut session = fixture.session(sdk.root(), CheckProfile::Full);
    let report = session.run();
    assert!(
        !report.is_complete(),
        "the API-gated rules stayed silent, so the report is not complete"
    );
    assert!(
        report.diagnostics().is_empty(),
        "and it found nothing wrong"
    );
    assert_eq!(report.api_gate(), ApiGate::UnknownLevel);
    assert_eq!(report.checked(), report.targets(), "the targets were read");
    assert!(!report.truncated());

    let reason = "arkts-check: warning: the SDK declares no readable API level (no sdk-pkg.json \
                  below the SDK root) while the full profile enables the API-level-gated ArkUI \
                  rules (7011/7013/7014); those rules stayed silent, so this report is \
                  incomplete\n";
    for format in ["human", "short", "json"] {
        let output = fixture.run(sdk.root(), &["--profile", "full", "--format", format]);
        assert_eq!(
            exit_code(&output),
            3,
            "{format}: an incomplete report must not share exit 0 with a clean one\nstderr: {}",
            stderr(&output)
        );
        assert_eq!(
            stderr(&output),
            reason,
            "{format}: the reason is on stderr, once"
        );
        if format == "json" {
            let document = json_report(&output);
            assert_eq!(document["apiGate"], "unknown-level");
            assert_eq!(document["profile"], "full");
            assert_eq!(document["truncated"], false);
            assert_eq!(document["checked"], 1);
            assert_eq!(document["diagnostics"], serde_json::json!([]));
        } else {
            assert_eq!(
                stdout(&output),
                "",
                "{format}: stdout stays the pure diagnostic list"
            );
        }
    }

    // No flag combination escapes the term: a policy that cannot fail and any
    // scheduling bound must both still report incomplete.
    for args in [
        vec!["--profile", "full", "--fail-on", "none"],
        vec!["--profile", "full", "--fail-on", "warning"],
        vec!["--profile", "full", "--max-parallel", "1"],
        vec!["--profile", "full", "--max-parallel", "64"],
        vec![
            "--profile",
            "full",
            "--format",
            "short",
            "--fail-on",
            "none",
        ],
    ] {
        let output = fixture.run(sdk.root(), &args);
        assert_eq!(
            exit_code(&output),
            3,
            "{args:?}: exit 3 is decided by completeness, before the fail-on policy"
        );
    }

    // The same environment under a profile that reaches no API-gated rule is a
    // complete run with a note, never exit 3.
    for (profile, reached) in [
        ("syntax", CheckProfile::SyntaxOnly),
        ("semantic", CheckProfile::Semantic),
    ] {
        let done = Fixture::new();
        done.write(MAIN, CLEAN_MAIN);
        let mut session = done.session(sdk.root(), reached);
        assert!(session.run().is_complete(), "{profile}: complete");

        let output = done.run(sdk.root(), &["--profile", profile]);
        assert_eq!(
            exit_code(&output),
            0,
            "{profile}: the exit code is unchanged"
        );
        assert_eq!(stdout(&output), "", "{profile}: nothing to report");
        assert_eq!(
            stderr(&output),
            format!(
                "arkts-check: warning: the SDK declares no readable API level (no \
                 sdk-pkg.json below the SDK root); the {profile} profile enables no \
                 API-gated rule, so the report is still complete\n"
            ),
            "{profile}: the warning must say why it does not matter"
        );
    }

    // No package at all is the absent-environment contract: warned, exit 0.
    let absent = tempfile::tempdir().expect("empty SDK root");
    let output = fixture.run(absent.path(), &["--profile", "full", "--format", "json"]);
    assert_eq!(exit_code(&output), 0);
    assert_eq!(stdout(&output), "");
    assert!(
        stderr(&output).contains("declares no SDK package"),
        "the absent environment is still announced: {}",
        stderr(&output)
    );
}

/// The *other* direction of
/// `an_indexed_sdk_without_an_api_level_is_incomplete_only_where_it_matters`,
/// pinned on its own so the boundary can fail one way at a time.
///
/// The same unreadable API level under a profile that reaches no API-gated rule
/// is a **complete** run with exit 0 — the term is not a blanket exit 3. Dropping
/// `ApiGate::is_satisfied()` from [`CheckReport::is_complete`] turns the `full`
/// pin above red and must leave this one green: a boundary pinned only inside the
/// `full` test cannot tell "the term is gone" from "the term is too wide", and
/// that is the failure mode a one-directional pin hides.
#[test]
fn an_unknown_api_level_is_complete_for_a_profile_that_cannot_use_it() {
    let sdk = Sdk::without_metadata();
    for (profile, reached) in [
        ("syntax", CheckProfile::SyntaxOnly),
        ("semantic", CheckProfile::Semantic),
    ] {
        let fixture = Fixture::new();
        fixture.write(MAIN, CLEAN_MAIN);
        let mut session = fixture.session(sdk.root(), reached);
        let report = session.run();
        assert!(
            report.is_complete(),
            "{profile}: the profile reaches no API-gated rule, so an unreadable API level \
             cannot make its report incomplete"
        );
        assert_eq!(
            report.api_gate(),
            ApiGate::NotRequired,
            "{profile}: the gate is not merely satisfied, it was never required"
        );
        assert!(
            report.diagnostics().is_empty(),
            "{profile}: an unreadable level invents no diagnostic"
        );

        for format in ["human", "short", "json"] {
            let output = fixture.run(sdk.root(), &["--profile", profile, "--format", format]);
            assert_eq!(
                exit_code(&output),
                0,
                "{profile}/{format}: exit code unchanged"
            );
            assert_eq!(
                stdout(&output),
                "",
                "{profile}/{format}: a complete clean run prints nothing in any format"
            );
            assert_eq!(
                stderr(&output),
                format!(
                    "arkts-check: warning: the SDK declares no readable API level (no \
                     sdk-pkg.json below the SDK root); the {profile} profile enables no \
                     API-gated rule, so the report is still complete\n"
                ),
                "{profile}/{format}: one note, and it says why it does not matter"
            );
        }
    }
}

/// The gate term is **profile**-scoped, so a `full` run over an SDK with no
/// readable level is incomplete even when no target of the project could have
/// received an API-gated rule (a non-ArkTS source, or a project with no target
/// at all). That is the conservative direction — the report never claims clean
/// over a rule that might have been reachable — and it is the price of binding
/// the term to the profile instead of to each file.
#[test]
fn the_api_gate_term_applies_to_a_project_with_no_arkui_target() {
    let sdk = Sdk::without_metadata();

    let ts = Fixture::new();
    ts.write("entry/src/main/ets/pages/plain.ts", PLAIN_TS_MAIN);
    let mut session = ts.session(sdk.root(), CheckProfile::Full);
    let report = session.run();
    assert_eq!(report.checked(), 1, "the TypeScript source was read");
    assert!(report.diagnostics().is_empty());
    assert_eq!(report.api_gate(), ApiGate::UnknownLevel);
    assert!(
        !report.is_complete(),
        "conservative: the profile reaches a rule the unknown level could have silenced"
    );
    let output = ts.run(sdk.root(), &["--profile", "full", "--format", "json"]);
    assert_eq!(exit_code(&output), 3);
    assert_eq!(json_report(&output)["apiGate"], "unknown-level");

    let empty = Fixture::new();
    let mut session = empty.session(sdk.root(), CheckProfile::Full);
    assert_eq!(session.run().targets(), 0);
    let output = empty.run(sdk.root(), &["--profile", "full", "--format", "json"]);
    assert_eq!(
        exit_code(&output),
        3,
        "zero targets is still a full-profile run over an SDK with no level"
    );
    assert_eq!(json_report(&output)["apiGate"], "unknown-level");
}

// ------------------------------------------------------- guard: JSON surface

/// The new term is part of every `arkts-check/1` document a run **prints**, not
/// only of the failing one: a caller can read the SDK gate without parsing
/// stderr in all three states a document is written for.
///
/// The name says exactly that much on purpose. A complete, clean run prints no
/// document at all — `render_json` returns empty when a report is complete and
/// has no diagnostics — so "every run carries the term" is a claim this pin
/// cannot and does not make: none of the three cases below is clean-and-complete
/// (`applied` carries a 7011, `not-required` a syntax error, `unavailable` a
/// fabricated 4001).
#[test]
fn the_api_gate_term_is_rendered_in_every_printed_document() {
    let sdk = Sdk::installed("26", "26.0.0");

    let gated = Fixture::new();
    gated.write(MAIN, BARE_STRUCT_MAIN);
    let applied = gated.run(
        &sdk.platform_dir(),
        &["--profile", "full", "--format", "json"],
    );
    assert_eq!(json_report(&applied)["apiGate"], "applied");

    let ungated = Fixture::new();
    ungated.write(MAIN, BROKEN_MAIN);
    let document = ungated.run(&sdk.platform_dir(), &["--format", "json"]);
    assert_eq!(
        json_report(&document)["apiGate"],
        "not-required",
        "a profile that reaches no API-gated rule says so"
    );

    let open = Fixture::new();
    open.write(MAIN, BARE_STRUCT_MAIN);
    let absent = open.run(
        Path::new("/nonexistent/sdk-root"),
        &["--profile", "full", "--format", "json"],
    );
    assert_eq!(exit_code(&absent), 0, "an absent SDK is not incompleteness");
    assert_eq!(json_report(&absent)["apiGate"], "unavailable");

    // A complete clean run prints no document at all, so there is no document
    // to carry the term: the renderer's "nothing to report" contract, not a
    // missing field.
    let clean = Fixture::new();
    clean.write(MAIN, CLEAN_MAIN);
    for format in ["human", "short", "json"] {
        let output = clean.run(
            &sdk.platform_dir(),
            &["--profile", "full", "--format", format],
        );
        assert_eq!(exit_code(&output), 0, "{format}: complete and clean");
        assert_eq!(stdout(&output), "", "{format}: nothing to report");
        assert_eq!(stderr(&output), "", "{format}: nothing to announce");
    }
}
