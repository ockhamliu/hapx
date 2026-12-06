// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Audit semantic, business, latency and Issue-owner case ledgers.
//!
//! Usage:
//!
//! ```text
//! hapx-debug-case-audit \
//!   --ledger semantic-ledger.jsonl \
//!   --business business-differences.jsonl \
//!   --latency latency-over30.jsonl \
//!   --categories completion-classification.jsonl \
//!   --owners owners.json \
//!   --provenance provenance.json \
//!   --expected-head "$(git rev-parse HEAD)" \
//!   --report case-audit.json \
//!   --require-owned
//! ```
//!
//! Exit codes: `0` every collection invariant passed; `1` the report was
//! written but a set/duplicate/ownership invariant failed; `2` usage or IO
//! error before a complete report could be written, including an unverified
//! provenance manifest unless `--allow-unbound` explicitly requests a
//! historical audit.

use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::UNIX_EPOCH,
};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use hapx_debug::case_audit::{
    AuditArtifactRole, AuditInputs, CASE_AUDIT_SCHEMA, CASE_AUDIT_VERSION, CaseAuditProvenance,
    CaseIdentified, CategoryRecord, InputMetadata, LatencyRecord, LedgerRecord, OwnerMap,
    ProvenanceArtifactObservation, ProvenanceInput, RunHeaderIdentity, RunHeaderObservation, audit,
    audit_provenance,
};

const USAGE: &str = "\
usage: hapx-debug-case-audit --ledger FILE --business FILE --report FILE
       [--provenance FILE --expected-head SHA | --allow-unbound]
       [--latency FILE] [--categories FILE] [--owners FILE] [--require-owned]

  --ledger FILE       complete semantic ledger (read-only JSONL)
  --business FILE     business-difference subset (read-only JSONL)
  --latency FILE      complete >30 ms case set (read-only JSONL)
  --categories FILE   optional caseId -> category enrichment ledger
  --owners FILE       Issue ownership JSON
  --report FILE       write the collection audit JSON here
  --provenance FILE   provenance manifest binding source, run header and artifacts
  --expected-head SHA exact 40-character source Git SHA expected from the manifest
  --allow-unbound     accept a missing/mismatched manifest as historical only;
                      the report is marked currentMatrix=false
  --require-owned     fail when a business or latency case has no owner
";

#[derive(Debug, Default)]
struct Args {
    ledger: Option<PathBuf>,
    business: Option<PathBuf>,
    report: Option<PathBuf>,
    latency: Option<PathBuf>,
    categories: Option<PathBuf>,
    owners: Option<PathBuf>,
    provenance: Option<PathBuf>,
    expected_head: Option<String>,
    allow_unbound: bool,
    require_owned: bool,
}

fn parse_args() -> Result<Args> {
    let mut args = Args::default();
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(flag, value)| {
                (flag, Some(value.to_owned()))
            });
        let mut value = |flag: &str| -> Result<String> {
            if let Some(value) = inline.clone() {
                return Ok(value);
            }
            arguments
                .next()
                .with_context(|| format!("{flag} needs a value"))
        };
        match flag {
            "--help" | "-h" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "--ledger" => args.ledger = Some(PathBuf::from(value(flag)?)),
            "--business" => args.business = Some(PathBuf::from(value(flag)?)),
            "--report" => args.report = Some(PathBuf::from(value(flag)?)),
            "--latency" => args.latency = Some(PathBuf::from(value(flag)?)),
            "--categories" => args.categories = Some(PathBuf::from(value(flag)?)),
            "--owners" => args.owners = Some(PathBuf::from(value(flag)?)),
            "--provenance" => args.provenance = Some(PathBuf::from(value(flag)?)),
            "--expected-head" => args.expected_head = Some(value(flag)?),
            "--allow-unbound" => args.allow_unbound = true,
            "--require-owned" => args.require_owned = true,
            other => bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }
    for (flag, value) in [
        ("--ledger", args.ledger.as_ref()),
        ("--business", args.business.as_ref()),
        ("--report", args.report.as_ref()),
    ] {
        if value.is_none() {
            bail!("{flag} is required\n\n{USAGE}");
        }
    }
    if args.require_owned && args.owners.is_none() {
        bail!("--require-owned needs --owners\n\n{USAGE}");
    }
    if args.expected_head.is_some() && args.provenance.is_none() {
        bail!("--expected-head needs --provenance\n\n{USAGE}");
    }
    Ok(args)
}

fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push_str(&format!("{byte:02x}"));
    }
    output
}

fn modified_at_ms(path: &Path) -> Result<u64> {
    let modified = fs::metadata(path)
        .with_context(|| format!("reading metadata for {}", path.display()))?
        .modified()
        .with_context(|| format!("reading modification time for {}", path.display()))?;
    Ok(modified
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0))
}

fn display_path(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

fn read_jsonl<T>(path: &Path) -> Result<(InputMetadata, Vec<T>)>
where
    T: DeserializeOwned + CaseIdentified,
{
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut records = Vec::new();
    let mut bytes = 0u64;
    let mut lines = 0u64;
    let mut blank_lines = 0u64;
    let mut buffer = String::new();
    loop {
        buffer.clear();
        let read = reader
            .read_line(&mut buffer)
            .with_context(|| format!("reading {}", path.display()))?;
        if read == 0 {
            break;
        }
        bytes = bytes.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        lines = lines.saturating_add(1);
        hasher.update(buffer.as_bytes());
        if buffer.trim().is_empty() {
            blank_lines = blank_lines.saturating_add(1);
            continue;
        }
        records.push(
            serde_json::from_str(&buffer)
                .with_context(|| format!("parsing {} line {}", path.display(), lines))?,
        );
    }
    Ok((
        InputMetadata {
            path: display_path(path),
            bytes,
            sha256: hex(hasher.finalize().as_slice()),
            lines,
            blank_lines,
            modified_at_ms: modified_at_ms(path)?,
        },
        records,
    ))
}

fn read_bytes(path: &Path) -> Result<(InputMetadata, Vec<u8>)> {
    let mut bytes = Vec::new();
    File::open(path)
        .with_context(|| format!("opening {}", path.display()))?
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {}", path.display()))?;
    let lines =
        u64::try_from(bytes.iter().filter(|byte| **byte == b'\n').count()).unwrap_or(u64::MAX);
    let blank_lines = u64::try_from(
        bytes
            .split(|byte| *byte == b'\n')
            .filter(|line| line.iter().all(u8::is_ascii_whitespace))
            .count(),
    )
    .unwrap_or(u64::MAX);
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok((
        InputMetadata {
            path: display_path(path),
            bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            sha256: hex(hasher.finalize().as_slice()),
            lines,
            blank_lines,
            modified_at_ms: modified_at_ms(path)?,
        },
        bytes,
    ))
}

fn read_owner_map(path: &Path) -> Result<(InputMetadata, OwnerMap)> {
    let (metadata, bytes) = read_bytes(path)?;
    let owners = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing owner map {}", path.display()))?;
    Ok((metadata, owners))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedRunHeader {
    #[serde(rename = "type")]
    kind: String,
    schema: String,
    schema_version: u32,
    run_id: String,
    generated_at_ms: u64,
    project: RecordedProject,
    plan: RecordedPlan,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedProject {
    fingerprint: String,
    selection_fingerprint: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedPlan {
    version: String,
    methods: Vec<String>,
}

impl From<RecordedRunHeader> for RunHeaderIdentity {
    fn from(header: RecordedRunHeader) -> Self {
        Self {
            kind: header.kind,
            schema: header.schema,
            schema_version: header.schema_version,
            run_id: header.run_id,
            generated_at_ms: header.generated_at_ms,
            plan_version: header.plan.version,
            methods: header.plan.methods,
            project_fingerprint: header.project.fingerprint,
            selection_fingerprint: header.project.selection_fingerprint,
        }
    }
}

fn resolve_manifest_path(manifest_path: &Path, recorded_path: &str) -> PathBuf {
    let path = PathBuf::from(recorded_path);
    if path.is_absolute() {
        path
    } else {
        manifest_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(path)
    }
}

fn load_provenance(path: &Path) -> Result<(InputMetadata, CaseAuditProvenance)> {
    let (metadata, bytes) = read_bytes(path)?;
    let mut manifest: CaseAuditProvenance = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing provenance manifest {}", path.display()))?;
    manifest.run_header.path =
        display_path(&resolve_manifest_path(path, &manifest.run_header.path));
    for artifact in &mut manifest.artifacts {
        artifact.path = display_path(&resolve_manifest_path(path, &artifact.path));
    }
    Ok((metadata, manifest))
}

struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
    bytes: u64,
    lines: u64,
    blank_lines: u64,
    line_has_content: bool,
}

impl<R> HashingReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes: 0,
            lines: 0,
            blank_lines: 0,
            line_has_content: false,
        }
    }

    fn observe(&mut self, bytes: &[u8]) {
        self.bytes = self
            .bytes
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        self.hasher.update(bytes);
        for byte in bytes {
            if *byte == b'\n' {
                self.lines = self.lines.saturating_add(1);
                if !self.line_has_content {
                    self.blank_lines = self.blank_lines.saturating_add(1);
                }
                self.line_has_content = false;
            } else if !byte.is_ascii_whitespace() {
                self.line_has_content = true;
            }
        }
    }

    fn finish(self) -> (u64, String, u64, u64) {
        (
            self.bytes,
            hex(self.hasher.finalize().as_slice()),
            self.lines,
            self.blank_lines,
        )
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.observe(&buffer[..read]);
        Ok(read)
    }
}

fn observe_run_header(path: &Path) -> RunHeaderObservation {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) => {
            return RunHeaderObservation {
                metadata: None,
                identity: None,
                error: Some(format!("opening {}: {error}", path.display())),
            };
        }
    };
    let mut reader = HashingReader::new(BufReader::new(file));
    let identity = {
        let mut deserializer = serde_json::Deserializer::from_reader(&mut reader);
        RecordedRunHeader::deserialize(&mut deserializer)
            .map(RunHeaderIdentity::from)
            .map_err(|error| format!("parsing run header {}: {error}", path.display()))
    };
    let drain_error = io::copy(&mut reader, &mut io::sink())
        .err()
        .map(|error| format!("reading run header {}: {error}", path.display()));
    let (bytes, sha256, lines, blank_lines) = reader.finish();
    let metadata = InputMetadata {
        path: display_path(path),
        bytes,
        sha256,
        lines,
        blank_lines,
        modified_at_ms: modified_at_ms(path).unwrap_or(0),
    };
    match identity {
        Ok(identity) => RunHeaderObservation {
            metadata: Some(metadata),
            identity: Some(identity),
            error: drain_error,
        },
        Err(parse_error) => RunHeaderObservation {
            metadata: Some(metadata),
            identity: None,
            error: Some(drain_error.unwrap_or(parse_error)),
        },
    }
}

fn run() -> Result<ExitCode> {
    let args = parse_args()?;
    let ledger_path = args.ledger.expect("validated");
    let business_path = args.business.expect("validated");
    let report_path = args.report.expect("validated");
    if args.provenance.is_none() && !args.allow_unbound {
        bail!(
            "provenance verification failed (manifest.present); supply a matching manifest, or \
             use --allow-unbound for a historical audit"
        );
    }
    let mut manifest_load_error = None;
    let provenance_result =
        args.provenance
            .as_deref()
            .and_then(|path| match load_provenance(path) {
                Ok(loaded) => Some(loaded),
                Err(error) => {
                    manifest_load_error = Some(format!("{error:#}"));
                    None
                }
            });
    if manifest_load_error.is_some() && !args.allow_unbound {
        bail!(
            "provenance verification failed (manifest.readable): {}; use --allow-unbound for a \
             historical audit",
            manifest_load_error
                .as_deref()
                .unwrap_or("unknown manifest error")
        );
    }
    let (ledger_metadata, ledger) = read_jsonl::<LedgerRecord>(&ledger_path)?;
    let (business_metadata, business) = read_jsonl::<LedgerRecord>(&business_path)?;
    let latency_result = args
        .latency
        .as_deref()
        .map(read_jsonl::<LatencyRecord>)
        .transpose()?;
    let category_result = args
        .categories
        .as_deref()
        .map(read_jsonl::<CategoryRecord>)
        .transpose()?;
    let owner_result = args.owners.as_deref().map(read_owner_map).transpose()?;
    let (latency_metadata, latency) = latency_result
        .as_ref()
        .map_or((None, &[][..]), |(metadata, rows)| {
            (Some(metadata), rows.as_slice())
        });
    let (category_metadata, categories) = category_result
        .as_ref()
        .map_or((None, &[][..]), |(metadata, rows)| {
            (Some(metadata), rows.as_slice())
        });
    let (owner_metadata, owners) = owner_result
        .as_ref()
        .map_or((None, None), |(metadata, map)| (Some(metadata), Some(map)));

    let run_header_observation = provenance_result
        .as_ref()
        .map(|(_, manifest)| observe_run_header(Path::new(&manifest.run_header.path)));
    let mut provenance_artifacts = vec![
        ProvenanceArtifactObservation {
            role: AuditArtifactRole::Ledger,
            metadata: &ledger_metadata,
        },
        ProvenanceArtifactObservation {
            role: AuditArtifactRole::Business,
            metadata: &business_metadata,
        },
    ];
    if let Some(metadata) = latency_metadata {
        provenance_artifacts.push(ProvenanceArtifactObservation {
            role: AuditArtifactRole::Latency,
            metadata,
        });
    }
    if let Some(metadata) = category_metadata {
        provenance_artifacts.push(ProvenanceArtifactObservation {
            role: AuditArtifactRole::Categories,
            metadata,
        });
    }
    let provenance = audit_provenance(ProvenanceInput {
        manifest: provenance_result.as_ref().map(|(_, manifest)| manifest),
        manifest_error: manifest_load_error.as_deref(),
        manifest_metadata: provenance_result.as_ref().map(|(metadata, _)| metadata),
        expected_head: args.expected_head.as_deref(),
        run_header: run_header_observation.as_ref(),
        artifacts: &provenance_artifacts,
    });
    if !provenance.is_verified() && !args.allow_unbound {
        let failures = provenance
            .checks
            .iter()
            .filter(|check| !check.passed)
            .map(|check| check.code.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "provenance verification failed ({failures}); supply a matching manifest, or use \
             --allow-unbound for a historical audit"
        );
    }

    let report = audit(AuditInputs {
        provenance: &provenance,
        ledger_metadata: &ledger_metadata,
        business_metadata: &business_metadata,
        latency_metadata,
        category_metadata,
        owner_metadata,
        ledger: &ledger,
        business: &business,
        latency,
        categories,
        owners,
    });
    let output = File::create(&report_path)
        .with_context(|| format!("creating report {}", report_path.display()))?;
    let mut writer = BufWriter::new(output);
    serde_json::to_writer_pretty(&mut writer, &report)?;
    writer.write_all(b"\n")?;

    let unique_inputs = report.inputs.ledger.duplicate_case_ids == 0
        && report.inputs.ledger.empty_case_ids == 0
        && report.inputs.business.duplicate_case_ids == 0
        && report.inputs.business.empty_case_ids == 0
        && report
            .inputs
            .latency
            .as_ref()
            .is_none_or(|input| input.duplicate_case_ids == 0 && input.empty_case_ids == 0)
        && report
            .inputs
            .categories
            .as_ref()
            .is_none_or(|input| input.duplicate_case_ids == 0 && input.empty_case_ids == 0);
    let owned = !args.require_owned || report.owners.has_no_unowned_cases();
    eprintln!(
        "{} v{}: provenance={:?} current_matrix={} ledger={} business={} latency={} \
         set_exact={} unique_inputs={} owners={} report={}",
        CASE_AUDIT_SCHEMA,
        CASE_AUDIT_VERSION,
        provenance.status,
        provenance.current_matrix,
        report.sets.ledger_cases,
        report.sets.business_cases,
        report.sets.latency_cases,
        report.sets.is_exact(),
        unique_inputs,
        if args.require_owned {
            report.owners.has_no_unowned_cases().to_string()
        } else {
            "not-required".to_owned()
        },
        report_path.display()
    );
    Ok(if report.sets.is_exact() && unique_inputs && owned {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::from(2)
        }
    }
}
