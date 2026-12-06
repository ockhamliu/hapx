use super::*;
use arkts_lsp_test_support::interaction_slo::{Terminal, WorkloadCell};

const NAMES: [&str; 8] = arkts_lsp_test_support::interaction_slo::WORKLOAD_SCENARIOS;
const PROBE_ID: i32 = 3_000_000;
const WAIT: std::time::Duration = CHILD_WAIT;
const FIRST: &str = "// 中文😀\nexport const WorkloadFirst = 1;\nexport const WorkloadTail = 2;\n";

struct Reading {
    cell: WorkloadCell,
    series: Series,
}

impl Reading {
    fn new(name: &str) -> Self {
        Self {
            cell: WorkloadCell {
                scenario: name.to_owned(),
                clock: Clock::EditorEndToEnd,
                expected_requests: match name {
                    "multi_edit_recovery_cold_oracle" => 6,
                    "sdk_reload" => 6,
                    "config_reload" => 4,
                    "mixed_background" => 10,
                    "cache_pressure" => 35,
                    "ten_million_functional_oracle" => 4,
                    "first_unvisited_file" | "large_directory" => 1,
                    _ => 0,
                },
                samples: Vec::new(),
                stats: Series::new().summarize(),
                judgement: Judgement::Unjudged {
                    reason: "scenario has not completed".to_owned(),
                },
                output_hashes: Vec::new(),
                cold_oracle_hashes: Vec::new(),
                runtime_snapshots: Vec::new(),
                versions: Vec::new(),
                input_hashes: Vec::new(),
                generations: Vec::new(),
                cleaned_up: false,
                unavailable: vec![
                    "server_protocol/server_compute clocks are not traced by scenario ids"
                        .to_owned(),
                    "no latency verdict: budgets and repetition belong to ".to_owned(),
                ],
            },
            series: Series::new(),
        }
    }

    fn input(&mut self, version: Option<i32>, text: &str) {
        if let Some(version) = version {
            self.cell.versions.push(version);
        }
        self.cell.input_hashes.push(workload_hash(text));
    }

    fn sample(
        &mut self,
        result: Result<(u64, Value), String>,
        oracle: impl FnOnce(&Value) -> bool,
    ) {
        self.series.push(match result {
            Ok((nanos, value)) => {
                self.cell
                    .output_hashes
                    .push(Some(workload_hash(&value.to_string())));
                Sample::answered(micros_of_nanos(nanos), oracle(&value))
            }
            Err(reason) => {
                self.cell.output_hashes.push(None);
                self.cell.unavailable.push(reason);
                Sample::terminal(Terminal::Failed, 0)
            }
        });
    }

    fn finish(mut self) -> WorkloadCell {
        self.cell.samples = self.series.samples().to_vec();
        self.cell.stats = self.series.summarize();
        self.cell.judgement = if self.cell.cleaned_up
            && self.cell.stats.count > 0
            && self.cell.stats.count == self.cell.expected_requests
            && self.cell.stats.oracle_passed == self.cell.stats.count
        {
            Judgement::NotJudged {
                reason: "functional oracle passed; no frozen latency verdict for this scenario ()"
                    .to_owned(),
            }
        } else {
            Judgement::Unjudged {
                reason: "missing/failed/cancelled attempts, oracle mismatch, or incomplete cleanup"
                    .to_owned(),
            }
        };
        self.cell
    }
}

fn symbols(uri: &str, id: i32) -> Message {
    protocol::request(
        id,
        "textDocument/documentSymbol",
        json!({"textDocument":{"uri":uri}}),
    )
}

fn symbol_names(value: &Value) -> Vec<String> {
    fn collect(value: &Value, names: &mut Vec<String>) {
        if let Some(items) = value.as_array() {
            for item in items {
                if let Some(name) = item.get("name").and_then(Value::as_str) {
                    names.push(name.to_owned());
                }
                collect(&item["children"], names);
            }
        }
    }
    let mut names = Vec::new();
    collect(value, &mut names);
    names.sort();
    names
}

fn has_symbol(value: &Value, expected: &str) -> bool {
    symbol_names(value).iter().any(|name| name == expected)
}

/// Both changes address UTF-16 line coordinates after the previous change.
fn multi_change(document: &mut DocumentDriver) -> Result<Message, String> {
    let text = "// 中文🧭\nexport const WorkloadMulti = 3;\nexport const WorkloadOther = 4;\n";
    let version = document.advance()?;
    document.text = Some(text.to_owned());
    let event = |line, old: &str, new: &str| lsp_types::TextDocumentContentChangeEvent {
        range: Some(lsp_types::Range::new(
            lsp_position(line, 0),
            lsp_position(line, old.encode_utf16().count() as u32),
        )),
        range_length: None,
        text: new.to_owned(),
    };
    Ok(protocol::did_change(
        &document.uri,
        version,
        vec![
            lsp_types::TextDocumentContentChangeEvent {
                range: Some(lsp_types::Range::new(
                    lsp_position(0, 5),
                    lsp_position(0, 7),
                )),
                range_length: None,
                text: "🧭".to_owned(),
            },
            event(
                1,
                "export const WorkloadFirst = 1;",
                "export const WorkloadMulti = 3;",
            ),
            event(
                2,
                "export const WorkloadTail = 2;",
                "export const WorkloadOther = 4;",
            ),
        ],
    ))
}

fn mutations(
    session: &mut impl ProbeSession,
    uri: &str,
    reading: &mut Reading,
    mut cold: impl FnMut(&str) -> Result<Value, String>,
) -> Result<(), String> {
    let mut document = DocumentDriver::new(uri);
    session.send(&document.open(FIRST)?)?;
    let result = (|| {
        let sequence = [
            FIRST.to_owned(),
            "// 中文🧭\nexport const WorkloadMulti = 3;\nexport const WorkloadOther = 4;\n".to_owned(),
            "// 中文😀\nexport const WorkloadInserted = 5;\nexport const WorkloadOther = 4;\nexport const WorkloadAdded = 6;\n".to_owned(),
            "// 中文😀\nexport const WorkloadInserted = ;\n".to_owned(),
            "// 中文😀\n".to_owned(),
            FIRST.to_owned(),
        ];
        for (index, text) in sequence.iter().enumerate() {
            if index == 1 {
                session.send(&multi_change(&mut document)?)?;
            } else if index > 1 {
                session.send(&document.change(text)?)?;
            }
            reading.input(Some(document.version), text);
            let id = PROBE_ID + index as i32;
            let expected = cold(text);
            reading.cell.cold_oracle_hashes.push(
                expected
                    .as_ref()
                    .ok()
                    .map(|value| workload_hash(&value.to_string())),
            );
            let answer = session.request_timed(id, symbols(uri, id), WAIT);
            reading.sample(answer, |value| {
                expected.as_ref().is_ok_and(|expected| value == expected)
                    && (index == 3 || index == 4 || !symbol_names(value).is_empty())
            });
        }
        Ok(())
    })();
    let closed = session.send(&document.close()?);
    result.and(closed)
}

struct RestoredFile {
    path: PathBuf,
    previous: Vec<u8>,
}

impl RestoredFile {
    fn replace(path: PathBuf, text: &[u8]) -> Result<Self, String> {
        let previous = std::fs::read(&path).map_err(|error| error.to_string())?;
        std::fs::write(&path, text).map_err(|error| error.to_string())?;
        Ok(Self { path, previous })
    }

    fn restore(&self) -> bool {
        std::fs::write(&self.path, &self.previous).is_ok()
    }
}

impl Drop for RestoredFile {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn fresh_symbols(
    options: &Options,
    environment: &HapxSession,
    args: &[&str],
    uri: &str,
    text: &str,
) -> Result<Value, String> {
    let mut fresh = Session::start(&options.binary, environment, &options.corpus_root, args)?;
    let result = (|| {
        fresh.initialize(&options.corpus_root)?;
        fresh.send(&protocol::did_open(uri, 1, text))?;
        let (_, value) = fresh.request_timed(PROBE_ID, symbols(uri, PROBE_ID), WAIT)?;
        fresh.send(&protocol::did_close(uri))?;
        Ok(value)
    })();
    let finished = fresh.finish()?.0.success();
    if !finished {
        return Err("cold oracle child failed shutdown".to_owned());
    }
    result
}

fn reload(
    session: &mut impl ProbeSession,
    reading: &mut Reading,
    id: i32,
) -> Result<Value, String> {
    let result = session.request_timed(
        id,
        protocol::request(id, "arkts/reloadProject", json!({})),
        WAIT,
    );
    if let Ok((_, value)) = &result
        && let Some(revision) = value["revision"].as_u64()
    {
        reading.cell.generations.push(revision);
    }
    let complete = result.as_ref().is_ok_and(|(_, value)| {
        value["complete"] == true && value["failures"] == 0 && value["truncated"] == false
    });
    let report = match &result {
        Ok((_, value)) if complete => Ok(value.clone()),
        Ok((_, value)) => Err(format!(
            "reload request {id} did not publish a complete generation: {value}"
        )),
        Err(error) => Err(format!("reload request {id} failed: {error}")),
    };
    reading.sample(result, |_| complete);
    report
}

fn sdk_member(
    session: &mut impl ProbeSession,
    uri: &str,
    reading: &mut Reading,
    expected: &str,
    id: i32,
) -> Result<(), String> {
    let text = "import { ZqSdkApiClass } from '@kit.ScaleKit';\nconst sdkProbe: ZqSdkApiClass = new ZqSdkApiClass();\nsdkProbe.\n";
    session.send(&protocol::did_open(uri, id, text))?;
    reading.input(Some(id), text);
    let request = protocol::request(
        id,
        "textDocument/completion",
        json!({"textDocument":{"uri":uri},"position":{"line":2,"character":9},"context":{"triggerKind":1}}),
    );
    let result = session.request_timed(id, request, WAIT);
    if let Ok((_, value)) = &result
        && !completion_labels(value)
            .iter()
            .any(|label| label == expected)
    {
        reading.cell.unavailable.push(format!(
            "SDK member witness expected {expected}, received {value}"
        ));
    }
    reading.sample(result, |value| {
        completion_complete(value)
            && completion_labels(value)
                .iter()
                .any(|label| label == expected)
    });

    session.send(&protocol::did_close(uri))
}

fn runtime_snapshot(
    session: &mut impl ProbeSession,
    reading: &mut Reading,
    id: i32,
) -> Option<Value> {
    let result = session.request_timed(
        id,
        protocol::request(id, "arkts/runtimeStats", json!({"level":"basic"})),
        WAIT,
    );
    let snapshot = result.as_ref().ok().map(|(_, value)| value.clone());
    if let Some(value) = &snapshot {
        reading.cell.runtime_snapshots.push(value.clone());
    }
    reading.sample(result, |value| {
        value["parse_cache"]["budget_bytes"]["value"]
            .as_u64()
            .is_some()
    });
    snapshot
}

fn pressure(
    session: &mut impl ProbeSession,
    ctx: &Ctx,
    reading: &mut Reading,
    mixed: bool,
    declarations: usize,
) -> Result<(), String> {
    let count = if mixed { 8 } else { 32 };
    let before = if mixed {
        None
    } else {
        Some(runtime_snapshot(session, reading, PROBE_ID + 300))
    };
    let mut open = Vec::new();
    let result = (|| {
        for index in 0..count {
            let uri = format!("{}-pressure-{index}.ets", ctx.page_uri);
            let mut text = format!("export const WorkloadPressure{index} = {index};\n");
            for member in 0..if mixed { 4 } else { declarations } {
                text.push_str(&format!("export function workload_{member}(x:number):number {{ return x + {member}; }}\n"));
            }
            session.send(&protocol::did_open(&uri, 1, &text))?;
            reading.input(Some(1), &text);
            open.push(uri);
        }
        let mut sent = Vec::new();
        for (index, uri) in open.iter().enumerate() {
            let id = PROBE_ID + index as i32;
            sent.push((id, Instant::now()));
            session.send(&symbols(uri, id))?;
        }
        if mixed {
            session.send(&protocol::did_open(&ctx.page_uri, 1, PAGE))?;
            open.push(ctx.page_uri.clone());
            sent.push((PROBE_ID + 100, Instant::now()));
            session.send(&Kind::CompletionMember.build(ctx, PROBE_ID + 100, &None))?;
            sent.push((PROBE_ID + 101, Instant::now()));
            session.send(&protocol::request(
                PROBE_ID + 101,
                "textDocument/diagnostic",
                json!({"textDocument":{"uri":ctx.page_uri}}),
            ))?;
        }
        // Read the whole batch without dropping out-of-order responses.
        let frames = session.batch_frames(&sent, WAIT);
        for ((id, _), frame) in sent.into_iter().zip(frames) {
            frame_sample(reading, frame, |value| {
                if id == PROBE_ID + 100 {
                    Kind::CompletionMember.oracle_reading(value).verdict == Some(true)
                } else if id == PROBE_ID + 101 {
                    Kind::Diagnostics.oracle(value)
                } else {
                    has_symbol(value, &format!("WorkloadPressure{}", id - PROBE_ID))
                }
            });
        }
        if !mixed {
            let uri = &open[0];
            let id = PROBE_ID + 200;
            reading.sample(session.request_timed(id, symbols(uri, id), WAIT), |value| {
                has_symbol(value, "WorkloadPressure0")
            });
            let after = runtime_snapshot(session, reading, PROBE_ID + 301);
            let before = before
                .flatten()
                .and_then(|value| value["parse_cache"]["evictions"]["value"].as_u64());
            let after = after.and_then(|value| value["parse_cache"]["evictions"]["value"].as_u64());
            if !matches!((before,after),(Some(before),Some(after)) if after>before) {
                reading.cell.unavailable.push(
                    "eviction unobserved: raise --pressure-declarations to judge it".to_owned(),
                );
            }
        }
        Ok(())
    })();
    let mut cleanup = true;
    for uri in open {
        cleanup &= session.send(&protocol::did_close(&uri)).is_ok();
    }
    if !cleanup {
        return Err("pressure document cleanup failed".to_owned());
    }
    result
}

fn frame_sample(
    reading: &mut Reading,
    frame: Result<(u64, lsp_server::Response), String>,
    oracle: impl FnOnce(&Value) -> bool,
) {
    match frame {
        Ok((nanos, frame))
            if frame
                .response_result
                .as_ref()
                .err()
                .is_some_and(|error| error.code == -32800 || error.code == -32802) =>
        {
            reading.cell.output_hashes.push(None);
            reading.series.push(Sample::terminal(
                Terminal::Cancelled,
                micros_of_nanos(nanos),
            ));
        }
        frame => {
            let result = frame.and_then(|(nanos, frame)| {
                frame
                    .response_result
                    .map(|value| (nanos, value))
                    .map_err(|error| format!("{error:?}"))
            });
            reading.sample(result, oracle);
        }
    }
}

pub(super) fn unavailable(reason: &str) -> Vec<WorkloadCell> {
    NAMES
        .into_iter()
        .map(|name| {
            let mut reading = Reading::new(name);
            reading.cell.unavailable.push(reason.to_owned());
            reading.cell.cleaned_up = true;
            reading.finish()
        })
        .collect()
}

pub(super) fn run(
    options: &Options,
    ctx: &Ctx,
    environment: &HapxSession,
    args: &[&str],
    manifest: &ScaleManifest,
) -> Vec<WorkloadCell> {
    NAMES
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            let mut reading = Reading::new(name);
            if index == 7 && manifest.size != "10m" {
                reading.cell.unavailable.push(format!(
                    "10M functional oracle unavailable on {} corpus",
                    manifest.size
                ));
                reading.cell.cleaned_up = true;
                return reading.finish();
            }
            eprintln!(
                "workload={name} phase=start planned={}",
                reading.cell.expected_requests
            );
            let result = execute(index, options, ctx, environment, args, &mut reading);
            if let Err(reason) = result {
                reading.cell.unavailable.push(reason);
            }
            let cell = reading.finish();
            eprintln!(
                "workload={} phase=done observed={} passed={} failed={} cancelled={} cleanup={}",
                cell.scenario,
                cell.stats.count,
                cell.stats.oracle_passed,
                cell.stats.failed,
                cell.stats.cancelled,
                cell.cleaned_up
            );
            cell
        })
        .collect()
}

fn execute(
    index: usize,
    options: &Options,
    ctx: &Ctx,
    environment: &HapxSession,
    args: &[&str],
    reading: &mut Reading,
) -> Result<(), String> {
    let directory = tempfile::Builder::new()
        .prefix("hapx-workload-1018-")
        .tempdir_in(ctx.page_path.parent().ok_or("page has no parent")?)
        .map_err(|error| error.to_string())?;
    let probe_path = directory.path().join("WorkloadCold.ets");
    let uri = path_to_uri(&probe_path);
    if index == 1 || index == 2 {
        for n in 0..if index == 2 { 4097 } else { 1 } {
            std::fs::write(
                directory.path().join(format!("Sibling{n:04}.ets")),
                format!("export const Sibling{n} = {n};\n"),
            )
            .map_err(|error| error.to_string())?;
        }
        std::fs::write(&probe_path, FIRST).map_err(|error| error.to_string())?;
    }
    let mut session = Session::start(&options.binary, environment, &options.corpus_root, args)?;
    let result = (|| {
        session.initialize(&options.corpus_root)?;
        match index {
            0 => mutations(&mut session, &uri, reading, |text| {
                fresh_symbols(options, environment, args, &uri, text)
            }),
            1 | 2 => {
                if index == 1 {
                    session.send(&protocol::did_open(&uri, 1, FIRST))?;
                    reading.input(Some(1), FIRST);
                    reading.sample(
                        session.request_timed(PROBE_ID, symbols(&uri, PROBE_ID), WAIT),
                        |value| has_symbol(value, "WorkloadFirst"),
                    );
                } else {
                    let text = "import {} from './Sibling4096';\n";
                    session.send(&protocol::did_open(&uri, 1, text))?;
                    reading.input(Some(1), text);
                    reading.input(
                        None,
                        "wide-directory entries=4097;target=Sibling4096;ordering=lexical",
                    );
                    let request = protocol::request(
                        PROBE_ID,
                        "textDocument/completion",
                        json!({"textDocument":{"uri":uri},"position":{"line":0,"character":text[..text.find("Sibling4096").expect("fixture prefix")+"Sibling4096".len()].encode_utf16().count()},"context":{"triggerKind":1}}),
                    );
                    reading.sample(session.request_timed(PROBE_ID, request, WAIT), |value| {
                        completion_labels(value)
                            .iter()
                            .any(|label| label.contains("Sibling4096"))
                    });
                }
                session.send(&protocol::did_close(&uri))
            }
            3 | 4 => {
                let before = reload(&mut session, reading, PROBE_ID)?;
                let path = if index == 3 {
                    environment.sdk_path("openharmony/ets/api/@ohos.scale.d.ts")
                } else {
                    options.corpus_root.join("build-profile.json5")
                };
                let old = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
                let changed = if index == 3 {
                    old.replace("zqSdkApiMember", "zqSdkReloadMember")
                } else {
                    let mut profile: Value =
                        json5::from_str(&old).map_err(|error| error.to_string())?;
                    let modules = profile["modules"]
                        .as_array_mut()
                        .ok_or("fixture profile modules absent")?;
                    modules.retain(|module| module["name"] == "feature_01");
                    if modules.len() != 1 {
                        return Err("fixture feature_01 module not unique".to_owned());
                    }
                    serde_json::to_string_pretty(&profile).map_err(|error| error.to_string())?
                };
                if old == changed {
                    return Err("reload fixture did not change its input".to_owned());
                }
                reading.input(None, &old);
                let guard = RestoredFile::replace(path, changed.as_bytes())?;
                reading.input(None, &changed);
                let changed_result =
                    reload(&mut session, reading, PROBE_ID + 1).and_then(|report| {
                        let targets = (before["targets"].as_u64(), report["targets"].as_u64());
                        if index == 4
                            && !matches!(targets, (Some(before), Some(after)) if after < before)
                        {
                            return Err(
                                "config reload did not reduce configured inventory".to_owned()
                            );
                        }
                        if index == 3 {
                            sdk_member(
                                &mut session,
                                &uri,
                                reading,
                                "zqSdkReloadMember",
                                PROBE_ID + 10,
                            )?;
                        }
                        Ok(())
                    });
                let restored = guard.restore();
                changed_result?;
                if !restored {
                    return Err("reload input restoration failed".to_owned());
                }
                let restored_report = reload(&mut session, reading, PROBE_ID + 2)?;
                if index == 4 && restored_report["targets"] != before["targets"] {
                    return Err("config restoration did not restore target inventory".to_owned());
                }
                if index == 3 {
                    sdk_member(&mut session, &uri, reading, "zqSdkApiMember", PROBE_ID + 11)?;
                }
                session.send(&protocol::did_open(&ctx.page_uri, 1, PAGE))?;
                let kind = if index == 3 {
                    Kind::DefinitionSdk
                } else {
                    Kind::DefinitionCrossFile
                };
                reading.sample(
                    session.request_timed(PROBE_ID + 3, kind.build(ctx, PROBE_ID + 3, &None), WAIT),
                    |value| kind.oracle(value),
                );
                session.send(&protocol::did_close(&ctx.page_uri))?;
                if !reading
                    .cell
                    .generations
                    .windows(2)
                    .all(|pair| pair[1] > pair[0])
                {
                    return Err("reload publication generation did not advance".to_owned());
                }
                Ok(())
            }
            5 | 6 => pressure(
                &mut session,
                ctx,
                reading,
                index == 5,
                options.pressure_declarations,
            ),
            7 => {
                session.send(&protocol::did_open(&ctx.page_uri, 1, PAGE))?;
                for (offset, kind) in [
                    Kind::CompletionMember,
                    Kind::CompletionArkUi,
                    Kind::DefinitionCrossFile,
                    Kind::References,
                ]
                .into_iter()
                .enumerate()
                {
                    let id = PROBE_ID + offset as i32;
                    reading.sample(
                        session.request_timed(id, kind.build(ctx, id, &None), WAIT),
                        |value| kind.oracle_reading(value).verdict == Some(true),
                    );
                }
                session.send(&protocol::did_close(&ctx.page_uri))?;
                Ok(())
            }
            _ => unreachable!(),
        }
    })();
    let finished = session.finish().is_ok_and(|(status, _)| status.success());
    let removed = directory.close().is_ok();
    reading.cell.cleaned_up = finished && removed && result.is_ok();
    result
}

#[cfg(test)]
mod tests {
    use super::super::workload_tests::with_protocol;
    use super::*;

    #[test]
    fn incremental_multiedits_recovery_match_fresh_protocol_answers() {
        let (cell, messages) = with_protocol(true, |wire, ctx| {
            let mut reading = Reading::new(NAMES[0]);
            mutations(wire, &ctx.page_uri, &mut reading, |text| {
                Ok(with_protocol(true, |fresh, cold_ctx| {
                    fresh
                        .send(&protocol::did_open(&cold_ctx.page_uri, 1, text))
                        .unwrap();
                    let (_, value) = fresh
                        .request_timed(PROBE_ID, symbols(&cold_ctx.page_uri, PROBE_ID), WAIT)
                        .unwrap();
                    // DocumentSymbol carries ranges and names, not the fixture's distinct URI.
                    value
                }))
            })
            .unwrap();
            (reading.finish(), wire.sent.clone())
        });
        assert_eq!(cell.versions, [1, 2, 3, 4, 5, 6]);
        assert_eq!(
            (
                cell.stats.count,
                cell.stats.oracle_passed,
                cell.stats.failed
            ),
            (6, 6, 0)
        );
        assert_eq!(cell.expected_requests, 6);
        assert!(messages.iter().any(|message| matches!(
            message,
            Message::Notification(n)
                if n.method == "textDocument/didChange"
                    && n.params["contentChanges"]
                        .as_array()
                        .is_some_and(|events| events.len() == 3)
        )));
        assert!(
            matches!(messages.last(), Some(Message::Notification(n)) if n.method == "textDocument/didClose")
        );
    }

    #[test]
    fn overlapping_mixed_and_churn_requests_preserve_their_oracles() {
        for mixed in [false, true] {
            let (cell, messages) = with_protocol(true, |wire, ctx| {
                let mut reading = Reading::new(if mixed { NAMES[5] } else { NAMES[6] });
                pressure(wire, ctx, &mut reading, mixed, 4).unwrap();
                (reading.finish(), wire.sent.clone())
            });
            assert_eq!(
                cell.stats.oracle_passed,
                if mixed { 10 } else { 35 },
                "{cell:?}"
            );
            assert_eq!(cell.stats.failed, 0);
            let opened = messages
                .iter()
                .filter(|message| {
                    matches!(
                        message,
                        Message::Notification(n) if n.method == "textDocument/didOpen"
                    )
                })
                .count();
            let closed = messages
                .iter()
                .filter(|message| {
                    matches!(
                        message,
                        Message::Notification(n) if n.method == "textDocument/didClose"
                    )
                })
                .count();
            assert_eq!(opened, closed);
        }
    }

    #[test]
    fn failed_batch_and_cancelled_attempts_remain_in_denominator() {
        let cell = with_protocol(true, |wire, ctx| {
            wire.fail_requests = true;
            let mut reading = Reading::new(NAMES[5]);
            pressure(wire, ctx, &mut reading, true, 4).unwrap();
            reading.finish()
        });
        assert_eq!(
            (
                cell.expected_requests,
                cell.stats.failed,
                cell.stats.oracle_passed
            ),
            (10, 10, 0)
        );
        let mut reading = Reading::new("terminals");
        frame_sample(
            &mut reading,
            Ok((
                0,
                lsp_server::Response::new_err(PROBE_ID.into(), -32800, "cancelled".to_owned()),
            )),
            |_| panic!("cancelled is not answered"),
        );
        reading.cell.expected_requests = 2;
        reading.series.push(Sample::terminal(Terminal::Retried, 5));
        let cell = reading.finish();
        assert_eq!(
            (
                cell.expected_requests,
                cell.stats.cancelled,
                cell.stats.retried
            ),
            (2, 1, 1)
        );
        assert_eq!(cell.stats.oracle_passed, 0);
    }

    #[test]
    fn out_of_order_frames_and_timeout_preserve_each_attempt() {
        let mut frames = vec![
            Message::Response(lsp_server::Response::new_ok(2.into(), json!(2))),
            Message::Response(lsp_server::Response::new_ok(1.into(), json!(1))),
        ]
        .into_iter();
        let batch = collect_frames(
            &[
                (1, Instant::now()),
                (2, Instant::now()),
                (3, Instant::now()),
            ],
            WAIT,
            |_| frames.next().ok_or("injected timeout".to_owned()),
        );
        assert_eq!(batch[0].as_ref().unwrap().1.id, 1.into());
        assert_eq!(batch[1].as_ref().unwrap().1.id, 2.into());
        assert!(batch[2].is_err());
    }

    #[test]
    fn changed_inputs_restore_after_failure_and_unwind() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("build-profile.json5");
        std::fs::write(&path, "{app:{products:[]}}").unwrap();
        let _ = std::panic::catch_unwind(|| {
            let _guard = RestoredFile::replace(path.clone(), b"{app:{products:[{}]}}").unwrap();
            panic!("injected reload failure");
        });
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "{app:{products:[]}}"
        );
    }
    #[test]
    fn never_opened_wide_directory_tail_is_a_real_protocol_path_answer() {
        use super::super::workload_tests::with_protocol_fixture;
        with_protocol_fixture(
            true,
            |fixture, io| {
                for index in 0..4097 {
                    io.add_file(
                        fixture.path(format!(
                            "entry/src/main/ets/pages/wide/Sibling{index:04}.ets"
                        )),
                        format!("export const Sibling{index} = {index};"),
                    );
                }
                io.add_file(
                    fixture.path("entry/src/main/ets/pages/wide/ZzzTail.ets"),
                    FIRST,
                );
            },
            |wire, ctx, _fixture, _| {
                let text = "import {} from './wide/Sibling4096';\n";
                wire.send(&protocol::did_open(&ctx.page_uri, 1, text))
                    .unwrap();
                let request = protocol::request(
                    PROBE_ID,
                    "textDocument/completion",
                    json!({"textDocument":{"uri":ctx.page_uri},"position":{"line":0,"character":text[..text.find("Sibling4096").expect("fixture prefix")+"Sibling4096".len()].encode_utf16().count()},"context":{"triggerKind":1}}),
                );
                let (_, value) = wire.request_timed(PROBE_ID, request, WAIT).unwrap();
                assert!(
                    completion_labels(&value)
                        .iter()
                        .any(|label| label.contains("Sibling4096")),
                    "{value}"
                );
                assert!(!wire.sent.iter().any(|message| matches!(
                    message,
                    Message::Notification(n)
                        if n.method == "textDocument/didOpen"
                            && n.params["textDocument"]["uri"]
                                .as_str()
                                .is_some_and(|uri| uri.contains("Sibling4096.ets"))
                )));
            },
        );
    }

    #[test]
    fn sdk_and_configuration_reload_publish_changed_and_restored_generations() {
        use super::super::workload_tests::with_protocol_fixture;
        with_protocol_fixture(
            true,
            |fixture, io| {
                let profile = fixture.path("build-profile.json5");
                let mut value: Value =
                    json5::from_str(arkts_lsp_test_support::sdk_fixture::BUILD_PROFILE).unwrap();
                value["modules"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name":"other","srcPath":"./other"}));
                let profile_text = serde_json::to_string(&value).unwrap();
                std::fs::write(&profile, &profile_text).unwrap();
                io.set_text(profile, profile_text);
                io.add_file(
                    fixture.path("other/src/main/module.json5"),
                    "{module:{name:'other',type:'har'}}",
                );
                io.add_file(
                    fixture.path("other/src/main/ets/Other.ets"),
                    "export const Other = 1;",
                );
                std::fs::create_dir_all(fixture.path("other/src/main/ets")).unwrap();
                std::fs::write(
                    fixture.path("other/src/main/module.json5"),
                    "{module:{module:{name:'other',type:'har'}}}",
                )
                .unwrap();
                std::fs::write(
                    fixture.path("other/src/main/ets/Other.ets"),
                    "export const Other = 1;",
                )
                .unwrap();
            },
            |wire, ctx, fixture, io| {
                let mut sdk = Reading::new(NAMES[3]);
                let before = reload(wire, &mut sdk, PROBE_ID).unwrap();
                let path = fixture.sdk_path("openharmony/ets/api/@ohos.scale.d.ts");
                io.set_text(
                    &path,
                    SDK_OHOS_TEXT.replace("zqSdkApiMember", "zqSdkReloadMember"),
                );
                reload(wire, &mut sdk, PROBE_ID + 1).unwrap();
                let uri = format!("{}-sdk.ets", ctx.page_uri);
                sdk_member(wire, &uri, &mut sdk, "zqSdkReloadMember", PROBE_ID + 10).unwrap();
                io.set_text(&path, SDK_OHOS_TEXT);
                reload(wire, &mut sdk, PROBE_ID + 2).unwrap();
                sdk_member(wire, &uri, &mut sdk, "zqSdkApiMember", PROBE_ID + 11).unwrap();
                assert_eq!(
                    sdk.series.summarize().oracle_passed,
                    5,
                    "{:?}",
                    sdk.cell.unavailable
                );
                assert!(
                    sdk.cell
                        .generations
                        .windows(2)
                        .all(|pair| pair[1] > pair[0])
                );
                let mut config = Reading::new(NAMES[4]);
                io.set_text(
                    fixture.path("build-profile.json5"),
                    arkts_lsp_test_support::sdk_fixture::BUILD_PROFILE,
                );
                std::fs::write(
                    fixture.path("build-profile.json5"),
                    arkts_lsp_test_support::sdk_fixture::BUILD_PROFILE,
                )
                .unwrap();
                let changed = reload(wire, &mut config, PROBE_ID + 20).unwrap();
                assert!(changed["targets"].as_u64().unwrap() < before["targets"].as_u64().unwrap());
                let mut original: Value =
                    json5::from_str(arkts_lsp_test_support::sdk_fixture::BUILD_PROFILE).unwrap();
                original["modules"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name":"other","srcPath":"./other"}));
                io.set_text(fixture.path("build-profile.json5"), original.to_string());
                std::fs::write(fixture.path("build-profile.json5"), original.to_string()).unwrap();
                let restored = reload(wire, &mut config, PROBE_ID + 21).unwrap();
                assert_eq!(restored["targets"], before["targets"]);
            },
        );
    }

    #[test]
    fn per_request_batch_clocks_do_not_become_the_slowest_response_clock() {
        let start = Instant::now();
        let mut ordinal = 0;
        let frames = collect_frames(&[(1, start), (2, start)], WAIT, |_| {
            ordinal += 1;
            Ok(Message::Response(lsp_server::Response::new_ok(
                ordinal.into(),
                json!(ordinal),
            )))
        });
        assert!(frames[0].as_ref().unwrap().0 <= frames[1].as_ref().unwrap().0);
        assert_eq!(frames[0].as_ref().unwrap().1.id, 1.into());
    }

    #[test]
    fn oracle_mismatch_and_missing_attempts_cannot_become_a_passed_cell() {
        let mut reading = Reading::new(NAMES[0]);
        reading.cell.cleaned_up = true;
        reading.sample(Ok((500, json!([]))), |_| false);
        let cell = reading.finish();
        assert_eq!(
            (
                cell.expected_requests,
                cell.stats.count,
                cell.stats.oracle_passed
            ),
            (6, 1, 0)
        );
        assert!(matches!(cell.judgement, Judgement::Unjudged { .. }));
        let deferred = unavailable("injected unmeasured scenario");
        assert_eq!(deferred.len(), NAMES.len());
        assert!(
            deferred
                .iter()
                .all(|row| row.stats.count == 0
                    && matches!(row.judgement, Judgement::Unjudged { .. }))
        );
    }
}
