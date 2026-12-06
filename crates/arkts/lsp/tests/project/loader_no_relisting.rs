//! A multi-batch enumeration lists each directory **at most once** (M2).
//!
//! The enumeration is a resumable stack walk: a directory whose
//! listing is pending stays on the stack across a batch boundary, so a tree
//! larger than one batch resumes rather than restarts. This test is the
//! observable form of that claim — the provider is asked to list each directory
//! in the tree exactly once no matter how small the batch budget is — and it
//! exists because a restart-per-batch would still produce the right *file set*
//! while multiplying the load's IO by the number of batches.
//!
//! The counting provider is [`MemLoaderIo::log`], which records every read and
//! listing it answered.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::loader::{BatchBudget, LoadBudget, ProjectLoader};
use arkts_lsp::base_db::{LoadOp, MemLoaderIo};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{LanguageKind, path_to_uri};

const ROOT: &str = "/m2/project";
const ETS: &str = "/m2/project/entry/src/main/ets";

#[test]
fn a_multi_batch_enumeration_never_re_lists_a_directory() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(
        "/m2/project/entry/oh-package.json5",
        "{ \"name\": \"entry\", \"version\": \"1.0.0\" }\n",
    );
    // 200 files in the source root + 50 subdirectories with 4 files each. One
    // step-budget file per batch forces many batches over this tree.
    for index in 0..200 {
        let path = format!("{ETS}/f{index:03}.ets");
        io.add_file(&path, format!("export const v{index} = {index};\n"));
    }
    for dir in 0..50 {
        for file in 0..4 {
            let path = format!("{ETS}/sub{dir:02}/g{file}.ets");
            io.add_file(&path, "export const x = 1;\n");
        }
    }

    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS),
            language: LanguageKind::ArkTs,
            dependencies: Default::default(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "m2".to_string(),
    });

    let sdk = SdkModel::empty();
    let mut loader = ProjectLoader::new(io.as_ref(), &project, &sdk)
        .with_budget(LoadBudget::default())
        .with_batch(BatchBudget {
            files: 1,
            dirs: 1,
            bytes: 1,
        });
    let load = loader.load_project_with_resources(&[]);
    assert!(
        !load.report.truncated,
        "the whole tree fits the total budget: {load:?}"
    );
    assert_eq!(load.targets.len(), 400, "every source file is enumerated");
    assert!(
        load.report.provider_dirs > 40,
        "the tree really took many directory listings: {load:?}"
    );

    // Count how many times each directory was listed by the provider.
    let mut counts: HashMap<PathBuf, usize> = HashMap::new();
    for op in io.log() {
        if let LoadOp::ReadDir { path, .. } = op {
            *counts.entry(path).or_default() += 1;
        }
    }
    let mut repeated: Vec<(PathBuf, usize)> = counts
        .iter()
        .filter(|(_, count)| **count > 1)
        .map(|(dir, count)| (dir.clone(), *count))
        .collect();
    repeated.sort();
    assert!(
        repeated.is_empty(),
        "a directory listed more than once means the walk restarted instead of \
         resuming: {repeated:?}"
    );
}
