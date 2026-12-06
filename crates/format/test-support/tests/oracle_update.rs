//! Differ/updater tests against a fake formatter, including build pinning.
//!
//! The oracle is still the real `Oracle` implementation: only the executable it
//! names is a fake. The tests prove that a diff pass writes nothing, an update
//! pass rewrites oracle files (and exact expected files) plus the manifest
//! digests, and a second diff pass reports no drift.

use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use hapx_format_test_support::DriftKind;
use hapx_format_test_support::sha256_hex;
use hapx_format_test_support::{Case, Category, Language};
use hapx_format_test_support::{Classification, Corpus, Oracle, OracleIdentity, SyncMode};

const VERSION: &str = "26.0.0.851";
const BUILD: &str = "261.23567.138.36.2600851";

fn fake_app(root: &Path, script: &str, version: &str) -> PathBuf {
    let contents = root
        .join(format!("DevEco-Studio-{version}.app"))
        .join("Contents");
    fs::create_dir_all(contents.join("bin")).expect("bin");
    fs::create_dir_all(contents.join("Resources")).expect("Resources");
    let format_sh = contents.join("bin/format.sh");
    fs::write(&format_sh, format!("#!/bin/sh\n{script}")).expect("format.sh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&format_sh, fs::Permissions::from_mode(0o755))
            .expect("format.sh permissions");
    }
    fs::write(
        contents.join("Resources/product-info.json"),
        format!(
            "{{\"name\":\"DevEco Studio\",\"version\":\"{version}\",\"buildNumber\":\"{BUILD}\"}}"
        ),
    )
    .expect("product-info");
    format_sh
}

struct Sample<'a> {
    input: &'a [u8],
    oracle: &'a [u8],
    expected: &'a [u8],
    classification: Classification,
    issue: Option<u32>,
    reason: Option<&'a str>,
}

fn write_corpus(root: &Path, format_sh: &Path, sample: &Sample<'_>) -> Corpus {
    let case_root = root.join("cases/arkts/one");
    fs::create_dir_all(&case_root).expect("case directory");
    let input_path = case_root.join("input.ets");
    let oracle_path = case_root.join("oracle.ets");
    let expected_path = case_root.join("expected.ets");
    fs::write(&input_path, sample.input).expect("input");
    fs::write(&oracle_path, sample.oracle).expect("oracle");
    fs::write(&expected_path, sample.expected).expect("expected");

    let format_sh_sha = sha256_hex(&fs::read(format_sh).expect("format.sh bytes"));
    let oracle_tsv = format!(
        "key\tvalue\nproduct_name\tDevEco Studio\nproduct_version\t{VERSION}\nbuild_number\t{BUILD}\n\
         build_identity\tDS-{BUILD}\nformat_sh\t{}\nformat_sh_sha256\t{format_sh_sha}\n\
         args\t-allowDefaults\n",
        format_sh.display()
    );
    fs::write(root.join("oracle.tsv"), oracle_tsv).expect("oracle.tsv");
    let identity = OracleIdentity::from_file(&root.join("oracle.tsv")).expect("provenance");
    let case = Case {
        id: "arkts/one".to_owned(),
        language: Language::Arkts,
        category: Category::Success,
        classification: sample.classification,
        tags: vec!["declaration".to_owned()],
        input: input_path,
        oracle: oracle_path,
        expected: expected_path,
        input_sha256: sha256_hex(sample.input),
        oracle_sha256: sha256_hex(sample.oracle),
        expected_sha256: sha256_hex(sample.expected),
        ide_build: identity.manifest_build(),
        args: identity.args.clone(),
        issue: sample.issue,
        reason: sample.reason.map(str::to_owned),
    };
    Corpus::from_cases(root, identity, vec![case]).expect("fixture corpus")
}

#[cfg(unix)]
fn fixture(
    script: &str,
    sample: &Sample<'_>,
) -> (tempfile::TempDir, tempfile::TempDir, Oracle, Corpus) {
    let app = tempfile::tempdir().expect("app");
    let format_sh = fake_app(app.path(), script, VERSION);
    let corpus_root = tempfile::tempdir().expect("corpus");
    let corpus = write_corpus(corpus_root.path(), &format_sh, sample);
    let oracle = Oracle::from_format_sh(&format_sh).expect("fake formatter");
    (app, corpus_root, oracle, corpus)
}

#[test]
#[cfg(unix)]
fn a_diff_pass_reports_drift_and_writes_nothing() {
    let sample = Sample {
        input: b"const a=1\n",
        oracle: b"old oracle\n",
        expected: b"old oracle\n",
        classification: Classification::Exact,
        issue: None,
        reason: None,
    };
    let (_app, _root, oracle, mut corpus) = fixture("printf 'new oracle\\n' > \"$2\"\n", &sample);
    let committed = fs::read(&corpus.cases()[0].oracle).expect("oracle");
    let report = oracle.sync(&mut corpus, SyncMode::Diff).expect("diff");
    assert_eq!(report.drift.len(), 1);
    assert_eq!(report.drift[0].kind, DriftKind::OracleAndExpected);
    assert!(!report.updated);
    assert_eq!(
        fs::read(&corpus.cases()[0].oracle).expect("oracle"),
        committed,
        "the differ must not write"
    );
    assert!(report.render().contains("arkts/one"), "{}", report.render());
}

#[test]
#[cfg(unix)]
fn an_update_rewrites_an_exact_case_and_a_second_diff_is_clean() {
    let sample = Sample {
        input: b"const a=1\n",
        oracle: b"old oracle\n",
        expected: b"old oracle\n",
        classification: Classification::Exact,
        issue: None,
        reason: None,
    };
    let (_app, _root, oracle, mut corpus) =
        fixture("printf 'updated oracle\\n' > \"$2\"\n", &sample);
    let report = oracle.sync(&mut corpus, SyncMode::Update).expect("update");
    assert_eq!(report.drift.len(), 1);
    assert!(report.updated);
    assert_eq!(
        fs::read(&corpus.cases()[0].oracle).expect("oracle"),
        b"updated oracle\n"
    );
    assert_eq!(
        fs::read(&corpus.cases()[0].expected).expect("expected"),
        b"updated oracle\n",
        "an exact expected file follows the oracle"
    );
    let manifest = fs::read_to_string(corpus.root().join("manifest.tsv")).expect("manifest");
    assert!(
        manifest.contains(&sha256_hex(b"updated oracle\n")),
        "the manifest must record the new digests: {manifest}"
    );
    let provenance = fs::read_to_string(corpus.root().join("oracle.tsv")).expect("provenance");
    assert!(
        provenance.contains("product_version\t26.0.0.851"),
        "{provenance}"
    );
    assert!(
        provenance.contains(&format!(
            "format_sh_sha256\t{}",
            oracle.identity().format_sh_sha256()
        )),
        "{provenance}"
    );
    let after = oracle
        .sync(&mut corpus, SyncMode::Diff)
        .expect("second diff");
    assert!(after.is_clean(), "{}", after.render());
}

#[test]
#[cfg(unix)]
fn an_update_records_the_oracle_identity_when_provenance_is_absent() {
    let sample = Sample {
        input: b"const a=1\n",
        oracle: b"old\n",
        expected: b"old\n",
        classification: Classification::Exact,
        issue: None,
        reason: None,
    };
    let (_app, _root, oracle, mut corpus) = fixture("printf 'new\n' > \"$2\"\n", &sample);
    let provenance_path = corpus.root().join("oracle.tsv");
    fs::remove_file(&provenance_path).expect("remove provenance");
    oracle.sync(&mut corpus, SyncMode::Update).expect("update");
    let provenance = fs::read_to_string(&provenance_path).expect("recorded provenance");
    assert!(
        provenance.contains("product_name\tDevEco Studio"),
        "{provenance}"
    );
    assert!(
        provenance.contains("build_identity\tDS-261.23567.138.36.2600851"),
        "{provenance}"
    );
    assert!(
        provenance.contains(&format!(
            "format_sh_sha256\t{}",
            oracle.identity().format_sh_sha256()
        )),
        "{provenance}"
    );
}

#[test]
#[cfg(unix)]
fn an_update_keeps_the_safety_target_and_only_replaces_the_oracle() {
    let sample = Sample {
        input: b"safe input\n",
        oracle: b"old oracle\n",
        expected: b"safe input\n",
        classification: Classification::SafetyDivergence,
        issue: None,
        reason: Some("the backend keeps the safe bytes"),
    };
    let (_app, _root, oracle, mut corpus) =
        fixture("printf 'new unsafe oracle\\n' > \"$2\"\n", &sample);
    let report = oracle.sync(&mut corpus, SyncMode::Update).expect("update");
    assert_eq!(report.drift[0].kind, DriftKind::OracleOnly);
    assert_eq!(
        fs::read(&corpus.cases()[0].oracle).expect("oracle"),
        b"new unsafe oracle\n"
    );
    assert_eq!(
        fs::read(&corpus.cases()[0].expected).expect("expected"),
        b"safe input\n",
        "a safety target is never auto-adopted from the oracle"
    );
    let after = oracle
        .sync(&mut corpus, SyncMode::Diff)
        .expect("second diff");
    assert!(after.is_clean(), "{}", after.render());
}

#[test]
#[cfg(unix)]
fn an_oracle_that_now_matches_the_safety_target_fails_instead_of_auto_accepting() {
    let sample = Sample {
        input: b"safe input\n",
        oracle: b"old oracle\n",
        expected: b"safe input\n",
        classification: Classification::SafetyDivergence,
        issue: None,
        reason: Some("the backend keeps the safe bytes"),
    };
    let (_app, _root, oracle, mut corpus) = fixture("printf 'safe input\\n' > \"$2\"\n", &sample);
    let error = oracle
        .sync(&mut corpus, SyncMode::Update)
        .expect_err("a changed classification must be reviewed");
    assert!(error.contains("no longer holds"), "{error}");
    assert_eq!(
        fs::read(&corpus.cases()[0].oracle).expect("oracle"),
        b"old oracle\n",
        "no write may happen before the classification check"
    );
}

#[test]
fn a_different_ide_build_is_refused_before_any_run() {
    let app = tempfile::tempdir().expect("app");
    let format_sh = fake_app(app.path(), "printf 'new\\n' > \"$2\"\n", "26.0.0.999");
    let root = tempfile::tempdir().expect("corpus");
    let sample = Sample {
        input: b"const a=1\n",
        oracle: b"old\n",
        expected: b"old\n",
        classification: Classification::Exact,
        issue: None,
        reason: None,
    };
    let mut corpus = write_corpus(root.path(), &format_sh, &sample);
    let live = Oracle::from_format_sh(&format_sh).expect("fake formatter");
    let error = live
        .sync(&mut corpus, SyncMode::Diff)
        .expect_err("a build mismatch must fail");
    assert!(
        error.contains("does not match corpus provenance"),
        "{error}"
    );
}

#[test]
fn a_changed_format_sh_hash_is_refused_before_any_run() {
    let app = tempfile::tempdir().expect("app");
    let format_sh = fake_app(app.path(), "printf 'old\\n' > \"$2\"\n", VERSION);
    let root = tempfile::tempdir().expect("corpus");
    let sample = Sample {
        input: b"const a=1\n",
        oracle: b"old\n",
        expected: b"old\n",
        classification: Classification::Exact,
        issue: None,
        reason: None,
    };
    let mut corpus = write_corpus(root.path(), &format_sh, &sample);
    fs::write(&format_sh, "#!/bin/sh\nprintf 'different\\n' > \"$2\"\n").expect("new script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&format_sh, fs::Permissions::from_mode(0o755)).expect("mode");
    }
    let live = Oracle::from_format_sh(&format_sh).expect("fake formatter");
    let error = live
        .sync(&mut corpus, SyncMode::Diff)
        .expect_err("a changed script must fail");
    assert!(error.contains("SHA-256"), "{error}");
    assert!(
        error.contains("does not match corpus provenance"),
        "{error}"
    );
}

#[test]
fn the_update_mode_is_explicit() {
    assert_eq!(SyncMode::parse("").expect("empty"), SyncMode::Diff);
    assert_eq!(SyncMode::parse("0").expect("0"), SyncMode::Diff);
    assert_eq!(SyncMode::parse("false").expect("false"), SyncMode::Diff);
    assert_eq!(SyncMode::parse("1").expect("1"), SyncMode::Update);
    assert_eq!(SyncMode::parse("true").expect("true"), SyncMode::Update);
    assert!(SyncMode::parse("maybe").is_err());
}
