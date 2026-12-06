//! Opt-in real DevEco differ/updater.
//!
//! `cargo test` runs this test with the variable unset and prints the explicit
//! skip line. To verify or update, point the variable at the installed
//! formatter and (for an update) set the mode explicitly:
//!
//! ```text
//! HAPX_DEVECO_FORMAT_SH=/Applications/DevEco-Studio-<version>.app/Contents/bin/format.sh \
//!   cargo test -p hapx-format --test deveco_oracle_opt_in -- --nocapture
//! HAPX_DEVECO_FORMAT_SH=... HAPX_DEVECO_UPDATE=1 \
//!   cargo test -p hapx-format --test deveco_oracle_opt_in -- --nocapture
//! ```
//!
//! The environment variable is the only entry point: there is no discovery and
//! no fallback. A set-but-wrong path panics; an unset variable skips loudly.

use hapx_format_test_support::oracle::ENV_VAR;
use hapx_format_test_support::{Corpus, Oracle, SyncMode};

#[test]
fn the_opt_in_deveco_oracle_matches_the_committed_corpus() {
    let oracle = match Oracle::from_env() {
        Ok(Some(oracle)) => oracle,
        Ok(None) => {
            eprintln!(
                "HAPX-SKIP: {ENV_VAR} is not set: the real DevEco oracle differ/updater is disabled"
            );
            return;
        }
        Err(reason) => panic!("HAPX-SKIP: {reason}"),
    };
    let mode = SyncMode::from_env().expect("HAPX_DEVECO_UPDATE must be an explicit mode");
    println!("{}", oracle.identity().manifest_build());
    println!("{}", oracle.identity().format_sh.display());
    println!("format.sh sha256 {}", oracle.identity().format_sh_sha256());

    let mut corpus = Corpus::load_default().expect("committed corpus must load and validate");
    let report = oracle
        .sync(&mut corpus, mode)
        .expect("DevEco oracle sync must complete");
    println!("{}", report.render());

    if mode == SyncMode::Update && !report.is_clean() {
        let after = oracle
            .sync(&mut corpus, SyncMode::Diff)
            .expect("a second differ pass after an update must complete");
        println!("{}", after.render());
        assert!(
            after.is_clean(),
            "the updater must be idempotent: {}",
            after.render()
        );
    } else {
        assert!(
            report.is_clean(),
            "the committed corpus drifted from the recorded DevEco build: {}",
            report.render()
        );
    }
}
