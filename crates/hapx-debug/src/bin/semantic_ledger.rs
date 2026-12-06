// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Offline semantic adjudication of a `hapx-debug` v2 JSONL report.
//!
//! The tool streams a compare report, classifies every raw disagreement with
//! the semantic view, and writes the per-`caseId` ledger, the item-level
//! diagnostic/symbol ledgers and one machine-readable report. It never changes
//! the input: the recorded raw answers are only read.
//!
//! Usage:
//!
//! ```text
//! hapx-debug-semantic-ledger \
//!   --comparison matrix.jsonl --triage case-triage.jsonl \
//!   --report report.json --ledger ledger.jsonl \
//!   --diagnostic-items diagnostic-items.jsonl --symbol-keys symbol-keys.jsonl
//! ```
//!
//! Exit codes: `0` wrote the report and the `caseId` sets are equal; `1` wrote
//! the report but the set validation failed; `2` a usage or IO error before a
//! complete report could be written.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::File,
    io::{BufRead, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context as _, Result, bail};
use sha2::{Digest, Sha256};

use hapx_debug::adjudicate::{
    self, AdjudicationReport, CaseIdCheck, InputFile, Inputs, Ledger, ReportLine, RunHeader,
    TriageRecord,
};

const USAGE: &str = "\
usage: hapx-debug-semantic-ledger --comparison FILE [--triage FILE] --report FILE --ledger FILE
       [--diagnostic-items FILE] [--symbol-keys FILE] [--project-root DIR]

  --comparison FILE        v2 JSONL compare report to adjudicate (read-only)
  --triage FILE            baseline case triage JSONL used for the prior state and set check
  --report FILE            write the adjudication report JSON here
  --ledger FILE            write one adjudicated row per raw disagreement here
  --diagnostic-items FILE  write the official diagnostic item ledger here
  --symbol-keys FILE       write the official document/workspace symbol key ledger here
  --project-root DIR       override the project root recorded in the run header
";

#[derive(Debug, Default)]
struct Args {
    comparison: Option<PathBuf>,
    triage: Option<PathBuf>,
    report: Option<PathBuf>,
    ledger: Option<PathBuf>,
    diagnostic_items: Option<PathBuf>,
    symbol_keys: Option<PathBuf>,
    project_root: Option<PathBuf>,
}

fn parse_args() -> Result<Args> {
    let mut args = Args::default();
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        let (flag, inline) = match argument.split_once('=') {
            Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
            None => (argument, None),
        };
        let mut value = |flag: &str| -> Result<String> {
            if let Some(value) = inline.clone() {
                return Ok(value);
            }
            arguments
                .next()
                .with_context(|| format!("{flag} needs a value"))
        };
        match flag.as_str() {
            "--help" | "-h" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "--comparison" => args.comparison = Some(PathBuf::from(value(&flag)?)),
            "--triage" => args.triage = Some(PathBuf::from(value(&flag)?)),
            "--report" => args.report = Some(PathBuf::from(value(&flag)?)),
            "--ledger" => args.ledger = Some(PathBuf::from(value(&flag)?)),
            "--diagnostic-items" => args.diagnostic_items = Some(PathBuf::from(value(&flag)?)),
            "--symbol-keys" => args.symbol_keys = Some(PathBuf::from(value(&flag)?)),
            "--project-root" => args.project_root = Some(PathBuf::from(value(&flag)?)),
            other => bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }
    if args.comparison.is_none() {
        bail!("--comparison is required\n\n{USAGE}");
    }
    if args.report.is_none() {
        bail!("--report is required\n\n{USAGE}");
    }
    if args.ledger.is_none() {
        bail!("--ledger is required\n\n{USAGE}");
    }
    Ok(args)
}

fn sha256_file(path: &Path) -> Result<(u64, String)> {
    let mut file =
        File::open(path).with_context(|| format!("opening {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    let mut bytes = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("reading {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        bytes += u64::try_from(read).unwrap_or(0);
    }
    Ok((bytes, hex(hasher.finalize().as_slice())))
}

fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push_str(&format!("{byte:02x}"));
    }
    output
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex(hasher.finalize().as_slice())
}

/// The frozen request documents, read at most once per file and accepted only
/// when the bytes still match the content hash recorded for the case.
#[derive(Default)]
struct DocumentCache {
    root: Option<PathBuf>,
    files: HashMap<String, Option<(String, String)>>,
}

impl DocumentCache {
    fn document(&mut self, file: &str, expected_sha: Option<&str>) -> Option<&str> {
        let expected_sha = expected_sha?;
        let root = self.root.as_ref()?;
        let entry = self.files.entry(file.to_owned()).or_insert_with(|| {
            let path = root.join(file);
            let bytes = std::fs::read(&path).ok()?;
            let hash = sha256_bytes(&bytes);
            let text = String::from_utf8(bytes).ok()?;
            Some((text, hash))
        });
        match entry {
            Some((text, hash)) if hash == expected_sha => Some(text.as_str()),
            _ => None,
        }
    }
}

fn load_triage(path: &Path) -> Result<(BTreeMap<String, TriageRecord>, BTreeSet<String>)> {
    let file =
        File::open(path).with_context(|| format!("opening triage input {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut records = BTreeMap::new();
    let mut case_ids = BTreeSet::new();
    for (index, line) in reader.lines().enumerate() {
        let line = line.with_context(|| format!("reading triage line {}", index + 1))?;
        if line.trim().is_empty() {
            continue;
        }
        let record: TriageRecord = serde_json::from_str(&line)
            .with_context(|| format!("parsing triage line {}", index + 1))?;
        case_ids.insert(record.case_id.clone());
        records.insert(record.case_id.clone(), record);
    }
    Ok((records, case_ids))
}

fn write_jsonl_line<T: serde::Serialize>(writer: &mut BufWriter<File>, value: &T) -> Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    Ok(())
}

fn run() -> Result<ExitCode> {
    let args = parse_args()?;
    let comparison_path = args.comparison.expect("validated");
    let report_path = args.report.expect("validated");
    let ledger_path = args.ledger.expect("validated");
    let triage_path = args.triage.clone();
    let mut triage = BTreeMap::new();
    let mut triage_case_ids = BTreeSet::new();
    if let Some(path) = triage_path.as_ref() {
        let (records, case_ids) = load_triage(path)?;
        triage = records;
        triage_case_ids = case_ids;
    }
    let (comparison_bytes, comparison_sha) = sha256_file(&comparison_path)?;
    let triage_input = match triage_path.as_ref() {
        Some(path) => {
            let (bytes, sha256) = sha256_file(path)?;
            Some(InputFile {
                path: Some(path.display().to_string()),
                bytes,
                sha256,
            })
        }
        None => None,
    };
    let input = File::open(&comparison_path)
        .with_context(|| format!("opening report {}", comparison_path.display()))?;
    let mut reader = BufReader::new(input);
    let ledger_file = File::create(&ledger_path)
        .with_context(|| format!("creating ledger {}", ledger_path.display()))?;
    let mut ledger_writer = BufWriter::new(ledger_file);
    let mut diagnostic_writer = args
        .diagnostic_items
        .as_ref()
        .map(|path| File::create(path).map(BufWriter::new))
        .transpose()
        .with_context(|| "creating diagnostic item ledger")?;
    let mut symbol_writer = args
        .symbol_keys
        .as_ref()
        .map(|path| File::create(path).map(BufWriter::new))
        .transpose()
        .with_context(|| "creating symbol key ledger")?;
    let mut project_root: Option<String> = args
        .project_root
        .as_ref()
        .map(|path| path.display().to_string());
    let mut documents = DocumentCache {
        root: project_root.as_ref().map(PathBuf::from),
        files: HashMap::new(),
    };
    let mut ledger = Ledger::default();
    let mut comparison_case_ids = BTreeSet::new();
    let mut comparison_duplicates = 0u64;
    let mut line_number = 0u64;
    let mut cases = 0u64;
    let mut document_missing = 0u64;
    let mut buffer = String::new();
    loop {
        buffer.clear();
        let read = reader
            .read_line(&mut buffer)
            .with_context(|| format!("reading report line {}", line_number + 1))?;
        if read == 0 {
            break;
        }
        line_number += 1;
        if buffer.trim().is_empty() {
            continue;
        }
        let line: ReportLine = serde_json::from_str(&buffer)
            .with_context(|| format!("parsing report line {line_number}"))?;
        if line.kind == "run" && project_root.is_none() {
            let header: RunHeader = serde_json::from_str(&buffer)
                .with_context(|| format!("parsing run header line {line_number}"))?;
            project_root = header.project_root().map(str::to_owned);
            documents.root = project_root.as_ref().map(PathBuf::from);
        }
        if line.kind != "result" {
            continue;
        }
        if let Some(case_id) = line.case_id.as_deref()
            && line
                .compare
                .as_ref()
                .and_then(|compare| compare.verdict.as_deref())
                == Some("disagree")
            && !comparison_case_ids.insert(case_id.to_owned())
        {
            comparison_duplicates += 1;
        }
        let method = line.method.clone().unwrap_or_default();
        let needs_document =
            method == "textDocument/completion" || method == "textDocument/codeAction";
        let document = if needs_document {
            match (line.file.as_deref(), line.content_sha256.as_deref()) {
                (Some(file), Some(sha)) => documents.document(file, Some(sha)),
                _ => None,
            }
        } else {
            None
        };
        if needs_document
            && document.is_none()
            && line
                .compare
                .as_ref()
                .and_then(|compare| compare.verdict.as_deref())
                == Some("disagree")
        {
            document_missing += 1;
        }
        let prior = line
            .case_id
            .as_deref()
            .and_then(|case_id| triage.get(case_id))
            .cloned();
        let Some(adjudication) =
            adjudicate::adjudicate(&line, prior.as_ref(), project_root.as_deref(), document)
        else {
            continue;
        };
        cases += 1;
        write_jsonl_line(&mut ledger_writer, &adjudication.case)?;
        if let Some(writer) = diagnostic_writer.as_mut() {
            for item in &adjudication.diagnostic_items {
                write_jsonl_line(writer, item)?;
            }
        }
        if let Some(writer) = symbol_writer.as_mut() {
            for key in &adjudication.symbol_keys {
                write_jsonl_line(writer, key)?;
            }
        }
        ledger.record(&adjudication);
    }
    ledger_writer
        .flush()
        .with_context(|| format!("flushing ledger {}", ledger_path.display()))?;
    if let Some(writer) = diagnostic_writer.as_mut() {
        writer.flush()?;
    }
    if let Some(writer) = symbol_writer.as_mut() {
        writer.flush()?;
    }
    let case_id_check = adjudicate::check_case_ids(
        &comparison_case_ids,
        &triage_case_ids,
        &ledger.case_ids,
        comparison_duplicates,
        ledger.duplicates,
    );
    if triage_path.is_none() {
        // Without triage there is no independent caseId set to compare; the
        // ledger still has to cover the report exactly.
        let mut check = case_id_check.clone();
        check.comparison_missing_from_triage = 0;
        check.triage_missing_from_comparison = 0;
        check.equal = check.duplicate_comparison_case_ids == 0
            && check.duplicate_ledger_case_ids == 0
            && check.missing_from_ledger == 0
            && check.unexpected_in_ledger == 0;
        return finish(
            &report_path,
            &ledger,
            check,
            InputFile {
                path: Some(comparison_path.display().to_string()),
                bytes: comparison_bytes,
                sha256: comparison_sha,
            },
            triage_input,
            cases,
            document_missing,
        );
    }
    finish(
        &report_path,
        &ledger,
        case_id_check,
        InputFile {
            path: Some(comparison_path.display().to_string()),
            bytes: comparison_bytes,
            sha256: comparison_sha,
        },
        triage_input,
        cases,
        document_missing,
    )
}

fn finish(
    report_path: &Path,
    ledger: &Ledger,
    case_id_check: CaseIdCheck,
    comparison: InputFile,
    triage: Option<InputFile>,
    cases: u64,
    document_missing: u64,
) -> Result<ExitCode> {
    let report = AdjudicationReport::new(Inputs { comparison, triage }, ledger, case_id_check);
    let file = File::create(report_path)
        .with_context(|| format!("creating report {}", report_path.display()))?;
    let mut writer = BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, &report)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    let totals = &report.totals;
    println!(
        "adjudicated {cases} raw disagreements: equivalent={} representational={} toolchain={} substantive={} unknown={}",
        totals.equivalent,
        totals.representational,
        totals.toolchain,
        totals.substantive,
        totals.unknown
    );
    println!(
        "caseId check: equal={} comparison={} triage={} ledger={} duplicateComparison={} duplicateLedger={} missingFromLedger={} unexpectedInLedger={} comparisonMissingFromTriage={} triageMissingFromComparison={}",
        report.case_id_check.equal,
        report.case_id_check.comparison_disagreements,
        report.case_id_check.triage_cases,
        report.case_id_check.ledger_cases,
        report.case_id_check.duplicate_comparison_case_ids,
        report.case_id_check.duplicate_ledger_case_ids,
        report.case_id_check.missing_from_ledger,
        report.case_id_check.unexpected_in_ledger,
        report.case_id_check.comparison_missing_from_triage,
        report.case_id_check.triage_missing_from_comparison,
    );
    println!(
        "diagnostic items registered: {} (official-only {}); symbol keys registered: {} (official {} shared {}); documents unavailable: {document_missing}",
        report.diagnostics.items,
        report.diagnostics.official_only,
        report.document_symbols.registered_keys,
        report.document_symbols.official_keys,
        report.document_symbols.shared_keys,
    );
    println!("report: {}", report_path.display());
    if report.case_id_check.equal {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("hapx-debug-semantic-ledger: {error:#}");
            ExitCode::from(2)
        }
    }
}
