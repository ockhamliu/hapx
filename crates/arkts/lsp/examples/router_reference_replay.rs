//! Replay the real RouterConstants references regression through native stdio.
//! Source changes are overlays and the SDK stub/cache live in a temporary session.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::hapx_session::HapxSession;
use arkts_lsp_test_support::performance::{CHILD_WAIT, Session, rss_of_process};
use arkts_lsp_test_support::protocol::{
    did_change, did_close, did_open, notify, references_request, request,
};
use lsp_server::{ErrorCode, Message, RequestId, Response};
use lsp_types::{Location, Position, Range, TextDocumentContentChangeEvent};
use serde_json::json;

const ETS: &str = "features/sampleFeatureE/src/main/ets";
const DECLARATION: &str = "RouterModule/constants/RouterConstants.ets";
const SYMBOL: &str = "sampleKey";
const EXPECTED: [(&str, u32, u32); 3] = [
    (DECLARATION, 17, 18),
    ("RouterModule/utils/RouterModule.ets", 30, 30),
    ("home/pages/SamplePage.ets", 183, 41),
];

fn locations(root: &Path, inserted_lines: u32) -> Vec<Location> {
    EXPECTED
        .iter()
        .map(|&(file, line, column)| {
            let line = line
                + if file == DECLARATION {
                    inserted_lines
                } else {
                    0
                };
            Location::new(
                path_to_uri(&root.join(ETS).join(file))
                    .parse()
                    .expect("file URI"),
                Range::new(
                    Position::new(line, column),
                    Position::new(line, column + SYMBOL.len() as u32),
                ),
            )
        })
        .collect()
}

fn verify(
    response: Response,
    expected: &[Location],
    cancelled: bool,
) -> Result<&'static str, String> {
    let id = response.id;
    let value = match response.response_result {
        Ok(value) => value,
        Err(error) if cancelled && error.code == ErrorCode::RequestCanceled as i32 => {
            return Ok("cancelled");
        }
        Err(error) => {
            return Err(format!(
                "request {id} failed ({}): {}",
                error.code, error.message
            ));
        }
    };
    let actual: Vec<Location> =
        serde_json::from_value(value).map_err(|error| format!("request {id}: {error}"))?;
    if actual.len() != expected.len() || !expected.iter().all(|item| actual.contains(item)) {
        return Err(format!(
            "request {id} returned {actual:?}, expected {expected:?}"
        ));
    }
    Ok("answered")
}

fn run(binary: &Path, root: &Path, extra_args: &[&str]) -> Result<(), String> {
    let root = root.canonicalize().map_err(|error| error.to_string())?;
    let binary = binary.canonicalize().map_err(|error| error.to_string())?;
    for (file, line, column) in EXPECTED {
        let source = std::fs::read_to_string(root.join(ETS).join(file))
            .map_err(|error| format!("{file}: {error}"))?;
        let name = source
            .lines()
            .nth(line as usize)
            .unwrap_or_default()
            .encode_utf16()
            .skip(column as usize)
            .take(SYMBOL.len());
        if !name.eq(SYMBOL.encode_utf16()) {
            return Err(format!(
                "source no longer matches oracle at {file}:{}",
                line + 1
            ));
        }
    }
    let path = root.join(ETS).join(DECLARATION);
    let source = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
    let uri = path_to_uri(&path);
    let environment = HapxSession::new();
    let mut session = Session::start(&binary, &environment, &root, extra_args)?;
    session.initialize(&root)?;
    // The reload result is the publication barrier for the measured requests.
    let ready = Instant::now();
    session.send(&request(19, "arkts/reloadProject", json!(null)))?;
    let report = session.expect_response(19, CHILD_WAIT)?;
    println!(
        "{}",
        json!({"id":19,"phase":"prepare","elapsed_us":ready.elapsed().as_micros(),"report":report})
    );
    if report["complete"] != true {
        return Err("project reload did not publish a complete file table".to_owned());
    }
    session.send(&did_open(&uri, 1, &source))?;
    for (id, inserted_lines) in [(20, 0), (21, 0), (22, 1), (23, 2), (24, 0)] {
        if id >= 22 {
            let text = format!(
                "{}{}",
                "// replay overlay\n".repeat(inserted_lines as usize),
                source
            );
            session.send(&did_change(
                &uri,
                id - 20,
                vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text,
                }],
            ))?;
        }
        let phase = match id {
            20 => "first",
            21 => "repeat",
            _ => "edit",
        };
        for attempt in 0..2 {
            let request_id = id + attempt * 100;
            let start = Instant::now();
            session.send(&references_request(
                request_id,
                &uri,
                Position::new(17 + inserted_lines, 27),
                true,
            ))?;
            let response = session.expect_response_frame(request_id, CHILD_WAIT)?;
            let elapsed = start.elapsed().as_micros();
            let error_code = response
                .response_result
                .as_ref()
                .err()
                .map(|error| error.code);
            match verify(response, &locations(&root, inserted_lines), false) {
                Ok(outcome) => {
                    println!(
                        "{}",
                        json!({"id":request_id,"phase":phase,"attempt":attempt,"outcome":outcome,"elapsed_us":elapsed})
                    );
                    break;
                }
                Err(reason) => {
                    println!(
                        "{}",
                        json!({"id":request_id,"phase":phase,"attempt":attempt,"outcome":"failed","elapsed_us":elapsed,"error_code":error_code,"reason":reason})
                    );
                    if attempt != 0 || error_code != Some(ErrorCode::ContentModified as i32) {
                        return Err(reason);
                    }
                }
            }
        }
    }
    let mut pending = BTreeMap::new();
    for id in [30, 31, 32] {
        pending.insert(RequestId::from(id), Instant::now());
        session.send(&references_request(id, &uri, Position::new(17, 27), true))?;
    }
    let cancelled = RequestId::from(31);
    session.send(&notify("$/cancelRequest", json!({"id":31})))?;
    let deadline = Instant::now() + CHILD_WAIT;
    let expected = locations(&root, 0);
    let mut failures = Vec::new();
    while !pending.is_empty() {
        let now = Instant::now();
        let frame = if now >= deadline {
            Err("concurrent response deadline elapsed".to_owned())
        } else {
            session.next_frame(deadline.duration_since(now))
        };
        let response = match frame {
            Ok(Message::Response(response)) => response,
            Ok(_) => continue,
            Err(reason) => {
                for id in pending.keys() {
                    println!(
                        "{}",
                        json!({"id":id.to_string(),"phase":"concurrent","outcome":"response_unavailable","reason":reason})
                    );
                }
                return Err(reason);
            }
        };
        let id = response.id.clone();
        let Some(started) = pending.remove(&id) else {
            failures.push(format!("duplicate or unexpected response {id}"));
            continue;
        };
        let elapsed = started.elapsed().as_micros();
        let error_code = response
            .response_result
            .as_ref()
            .err()
            .map(|error| error.code);
        match verify(response, &expected, id == cancelled) {
            Ok(outcome) => println!(
                "{}",
                json!({"id":id.to_string(),"phase":"concurrent","outcome":outcome,"elapsed_us":elapsed})
            ),
            Err(reason) => {
                println!(
                    "{}",
                    json!({"id":id.to_string(),"phase":"concurrent","outcome":"failed","elapsed_us":elapsed,"error_code":error_code,"reason":reason})
                );
                failures.push(reason);
            }
        }
    }
    println!(
        "{}",
        json!({"phase":"post_queries","server_rss_bytes":rss_of_process(session.pid())})
    );
    session.send(&did_close(&uri))?;
    let (status, stderr) = session.finish()?;
    if !status.success() {
        return Err(format!("hapx exited with {status}: {stderr}"));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [binary, root] => run(Path::new(binary), Path::new(root), &[]),
        [binary, root, trace] => run(
            Path::new(binary),
            Path::new(root),
            &["--lsp-trace-dir", trace],
        ),
        _ => Err("usage: router_reference_replay HAPX PROJECT [TRACE_DIR]".to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("router_reference_replay: {error}");
            ExitCode::FAILURE
        }
    }
}
