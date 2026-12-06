//! Opt-in pre-merge CLI/LSP byte-equality evidence.
//!
//! 's native deps are //; `hapx fmt` (, ) was not
//! merged when this test landed. The coordinator supplied the branch
//! binary explicitly, so this test is opt-in: `HAPX_FMT_CLI` names a built
//! `hapx` from that branch, and the test formats one temporary project with it,
//! then reproduces the same documents through the LSP formatting compute and
//! requires byte-identical bytes.
//!
//! Unset variable: the test prints `HAPX-SKIP:` and passes, like the DevEco
//! oracle tests. Once merges this can become a normal hermetic test by
//! building/invoking the workspace `hapx` directly.
//!
//! The range half of the contract is also checked here against the CLI's full
//! output for the one case where they are comparable: a whole-document range on
//! a single-statement file. `hapx fmt` has no range mode, so no other range is
//! claimed as CLI parity; the range contract itself is covered by
//! `protocol_formatting`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::features::format as formatting;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LineIndex, path_to_uri};
use arkts_lsp_test_support::answers::apply_edits;
use lsp_types::{
    DocumentFormattingParams, DocumentRangeFormattingParams, FormattingOptions, Position, Range,
    TextDocumentIdentifier, TextEdit,
};

fn skip_unless_oracle() -> Option<PathBuf> {
    match std::env::var_os("HAPX_FMT_CLI") {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            assert!(
                path.is_file(),
                "HAPX-SKIP: HAPX_FMT_CLI is set but is not a file: {}",
                path.display()
            );
            Some(path)
        }
        _ => {
            println!("HAPX-SKIP: HAPX_FMT_CLI is not set: the  CLI parity check is disabled");
            None
        }
    }
}

fn write(root: &Path, relative: &str, contents: &[u8]) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("fixture parent");
    std::fs::write(path, contents).expect("fixture write");
}

fn options(tab_size: u32) -> FormattingOptions {
    FormattingOptions {
        tab_size,
        insert_spaces: true,
        properties: HashMap::new(),
        trim_trailing_whitespace: None,
        insert_final_newline: None,
        trim_final_newlines: None,
    }
}

fn host_for(root: &Path, uri: &str, language_id: &str, text: &str) -> AnalysisHost {
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.to_path_buf(),
        workspace_uri: path_to_uri(root),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "formatting-cli-parity".to_owned(),
    });
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
    host.open(Document::from_lsp(uri, language_id, 1, text));
    host
}

fn pairs(edits: &[TextEdit]) -> Vec<(lsp_types::Range, String)> {
    let mut pairs: Vec<(lsp_types::Range, String)> = edits
        .iter()
        .map(|edit| (edit.range, edit.new_text.clone()))
        .collect();
    pairs.sort_by_key(|(range, _)| (range.start.line, range.start.character));
    let mut previous_end = (0, 0);
    for (range, _) in &pairs {
        assert!(
            (range.start.line, range.start.character) >= previous_end,
            "overlapping or unsorted edits: {pairs:?}"
        );
        previous_end = (range.end.line, range.end.character);
    }
    pairs
}

fn lsp_full(root: &Path, relative: &str, language_id: &str, text: &str, tab: u32) -> String {
    let uri = path_to_uri(&root.join(relative));
    let host = host_for(root, &uri, language_id, text);
    let snapshot = host.snapshot();
    let outcome = formatting::format_document(
        &snapshot,
        &DocumentFormattingParams {
            text_document: TextDocumentIdentifier {
                uri: uri.parse().expect("URI"),
            },
            options: options(tab),
            work_done_progress_params: Default::default(),
        },
    );
    assert!(
        outcome.notice.is_none(),
        "{relative}: LSP refused: {:?}",
        outcome.notice
    );
    apply_edits(text, &pairs(&outcome.edits))
}

fn lsp_whole_range(root: &Path, relative: &str, language_id: &str, text: &str, tab: u32) -> String {
    let uri = path_to_uri(&root.join(relative));
    let host = host_for(root, &uri, language_id, text);
    let snapshot = host.snapshot();
    let index = LineIndex::new(text);
    let end = index.position(text, arkts_lsp::text::TextPosition::new(text.len() as u32));
    let outcome = formatting::format_range(
        &snapshot,
        &DocumentRangeFormattingParams {
            text_document: TextDocumentIdentifier {
                uri: uri.parse().expect("URI"),
            },
            range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end,
            },
            options: options(tab),
            work_done_progress_params: Default::default(),
        },
    );
    assert!(
        outcome.notice.is_none(),
        "{relative}: LSP range refused: {:?}",
        outcome.notice
    );
    apply_edits(text, &pairs(&outcome.edits))
}

#[test]
fn the_155_cli_and_the_lsp_backend_are_byte_identical_for_same_options() {
    let Some(binary) = skip_unless_oracle() else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("project");
    write(
        &root,
        "build-profile.json5",
        b"{ app: { signingConfigs: [] }, modules: [ { name: 'entry', srcPath: './entry' } ] }\n",
    );
    write(
        &root,
        "entry/src/main/module.json5",
        b"{ name: 'entry', type: 'entry' }\n",
    );

    let fixtures: &[(&str, &str, &[u8], u32)] = &[
        (
            "entry/src/main/ets/Index.ets",
            "ets",
            b"@Entry\n@Component\nstruct Index {\n  @State count:number=0\n  build(){Column({space:12}){Text('hi').fontSize(24)}}\n}\n",
            2,
        ),
        (
            "entry/src/main/ets/Plain.ts",
            "typescript",
            b"export interface User{id:number;name:string}\nexport const user:User={id:1,name:'Ada'}\n",
            2,
        ),
        (
            "entry/src/main/ets/Plain.js",
            "javascript",
            b"function add(a,b){return a+b}\nconst greet=(name)=>{return 'Hello '+name}\n",
            4,
        ),
        (
            "entry/src/main/resources/base/element/string.json",
            "json",
            b"{\"name\":\"demo\",\"value\":[1,2,3]}\n",
            2,
        ),
        (
            "entry/src/main/ets/App.json5",
            "json5",
            b"{name:'demo',modules:[{name:'entry',srcPath:'./entry'}],}\n",
            2,
        ),
    ];
    for (relative, _, contents, _) in fixtures {
        write(&root, relative, contents);
    }

    let status = Command::new(&binary)
        .current_dir(&root)
        .args(["fmt", "--all"])
        .status()
        .unwrap_or_else(|error| panic!("run {}: {error}", binary.display()));
    assert!(
        status.success(),
        "the  CLI failed to format the fixture: {status:?}"
    );

    for (relative, language_id, contents, tab) in fixtures {
        let text = std::str::from_utf8(contents).expect("UTF-8 fixture");
        let cli = std::fs::read(root.join(relative)).expect("CLI output");
        let cli_text = std::str::from_utf8(&cli).expect("UTF-8 CLI output");
        let lsp = lsp_full(&root, relative, language_id, text, *tab);
        assert_eq!(
            lsp, cli_text,
            "{relative}: LSP and the  CLI differ for the same options"
        );
    }

    // Range parity is only meaningful where the CLI's whole-file output equals
    // a whole-document range: one top-level statement, no surrounding trivia.
    let single = "const a=1";
    write(&root, "entry/src/main/ets/Single.ets", single.as_bytes());
    let status = Command::new(&binary)
        .current_dir(&root)
        .args(["fmt", "entry/src/main/ets/Single.ets"])
        .status()
        .expect("run range fixture CLI");
    assert!(status.success(), "the  CLI failed on the range fixture");
    let cli = std::fs::read_to_string(root.join("entry/src/main/ets/Single.ets"))
        .expect("CLI single output");
    let lsp = lsp_whole_range(&root, "entry/src/main/ets/Single.ets", "ets", single, 2);
    assert_eq!(lsp, cli, "whole-document range vs  CLI");
}
