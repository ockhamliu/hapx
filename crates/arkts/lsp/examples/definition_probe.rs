//! Query-stage measurement for. Run in release mode with the
//! HarmonyOS fixture project and SDK roots. Timing is evidence, never a gate.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::query::QueryKind;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::position_of;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    assert_eq!(
        args.len(),
        3,
        "usage: definition_probe <project-root> <sdk-root>"
    );
    let root = Path::new(&args[1]);
    let sdk_root = Path::new(&args[2]);
    let project = Arc::new(ProjectModel::discover(root).expect("project"));
    let sdk = Arc::new(SdkModel::new(sdk_root.to_path_buf()));
    println!(
        "ambient_files={} ambient_names={}",
        sdk.ambient_files().len(),
        sdk.ambient_index().names().len()
    );
    let mut host = AnalysisHost::new(project, sdk);
    let cases = [
        ("entry/src/main/ets/pages/Index.ets", "Column", 0),
        ("entry/src/main/ets/pages/Index.ets", "Text", 0),
        ("entry/src/main/ets/pages/Index.ets", "fontSize", 0),
        (
            "entry/src/main/ets/entrybackupability/EntryBackupAbility.ets",
            "BackupExtensionAbility",
            1,
        ),
        (
            "entry/src/main/ets/entrybackupability/EntryBackupAbility.ets",
            "hilog",
            1,
        ),
    ];
    for (rel, _, _) in cases {
        let path = root.join(rel);
        let text = std::fs::read_to_string(&path).expect("source");
        host.open_document(Document::from_path(path_to_uri(&path), &path, 1, text));
    }
    let load = host.preload_project();
    println!("load={:?}", load.report);
    for fresh in [false, true] {
        let shared = host.snapshot();
        for round in 0..3 {
            for (rel, symbol, nth) in cases {
                let snapshot = if fresh {
                    host.snapshot()
                } else {
                    shared.clone()
                };
                let path = root.join(rel);
                let text = std::fs::read_to_string(&path).expect("source");
                let uri = path_to_uri(&path);
                let counters = snapshot.query_counters();
                let before = counters.executions(QueryKind::ModuleGraphLoad);
                let parses = counters.executions(QueryKind::Parse);
                let lowering = counters.executions(QueryKind::ItemTree);
                let start = Instant::now();
                let locations = definitions(&snapshot, &uri, position_of(&text, symbol, nth));
                println!(
                    "fresh={fresh} round={round} symbol={symbol} ms={:.3} loads={} parses={} lowerings={} locations={:?}",
                    start.elapsed().as_secs_f64() * 1000.0,
                    counters.executions(QueryKind::ModuleGraphLoad) - before,
                    counters.executions(QueryKind::Parse) - parses,
                    counters.executions(QueryKind::ItemTree) - lowering,
                    locations
                );
            }
        }
    }
}
