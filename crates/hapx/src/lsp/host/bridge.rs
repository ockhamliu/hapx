// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx serve lsp --shared`: a stdio bridge to the user's running `lsp-host`
//!
//! The bridge is a **transport adapter**, not a second server. It connects to
//! the endpoint `hapx serve lsp-host` binds (same configuration, same
//! precedence, same discovery record) and pumps standard LSP frames in both
//! directions. The host owns the session: lifecycle, workspaces, documents,
//! request ids, cancellation and project state never move into this process.
//!
//! Two behaviours are deliberately absent:
//!
//! * it never starts a host and never falls back to a standalone server — a
//!   missing or incompatible host is a diagnosis plus the command that starts
//!   it, then exit `1`;
//! * it never reconnects or replays. A host that disconnects ends the bridge so
//!   the client can initialize a new session; non-idempotent requests and
//!   unsaved documents are never silently retried.
//!
//! The one protocol edit is `initialize`: project-discovery values supplied on
//! this command line are merged **over** the client's
//! `initializationOptions.hapx.discovery` (the native server's documented
//! `CLI > client > default` precedence) before the frame reaches the host.
//! Everything else is forwarded verbatim, and stdout carries only framed LSP.

use std::{
    io::{BufReader, Write as _},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
    },
    thread,
};

use anyhow::{Result, anyhow};
use arkts_lsp::DiscoveryPreferences;
use lsp_server::{Message, Request};
use serde_json::{Map, Value, json};

use crate::{commands::serve::LspArgs, context::Context, output::UsageError};

use super::{
    ResolvedHost, Transport,
    client::{HostClient, HostReader, HostWriter},
    endpoint::SettingSource,
    read_discovery, resolve_user_endpoint,
};

/// Serve one `hapx serve lsp --shared` process until the client or the host
/// ends the connection.
///
/// Usage problems are [`UsageError`]s (exit `2`); a host that cannot be reached,
/// disconnects or does not speak the host protocol is an ordinary error
/// (exit `1`); a client that closes the session is a clean exit (`0`).
pub(crate) fn serve_shared(args: &LspArgs, context: &Context) -> Result<()> {
    reject_standalone_options(args)?;
    let preferences = cli_preferences(args)?;
    let endpoint = resolve_user_endpoint(args.transport, args.endpoint.as_deref())?;
    if context.verbose {
        eprintln!(
            "lsp-host bridge: endpoint {} ({})",
            endpoint.resolved.endpoint.display(),
            endpoint.resolved.endpoint_source.as_str()
        );
        eprintln!(
            "lsp-host bridge: transport {} ({})",
            endpoint.resolved.transport.as_str(),
            endpoint.resolved.transport_source.as_str()
        );
        eprintln!(
            "lsp-host bridge: forwarding standard LSP frames only; the host owns session state"
        );
    }
    let client = HostClient::connect(&endpoint.resolved.endpoint).map_err(|error| {
        missing_host_diagnosis(&endpoint.resolved, &endpoint.paths.runtime, &error)
    })?;
    pump(
        client,
        preferences,
        context.language_mode,
        &endpoint.resolved,
    )
}

/// The one object this command line adds to the host session.
fn cli_preferences(args: &LspArgs) -> Result<DiscoveryPreferences, UsageError> {
    DiscoveryPreferences::new(args.discovery, args.scan_depth, args.max_projects)
        .map_err(|error| UsageError(format!("{error}")))
}

/// Refuse native-only options that the shared host would otherwise ignore.
///
/// The host owns discovery, per-session budgets, backing policy and tracing, so
/// these standalone options have no wire representation. Accepting them would
/// be exactly the silent ignore the issue forbids; the diagnosis names the
/// alternative.
fn reject_standalone_options(args: &LspArgs) -> Result<(), UsageError> {
    let mut refused: Vec<&str> = Vec::new();
    if !args.project_paths.is_empty() {
        refused.push("--project-path");
    }
    if args.max_files.is_some() {
        refused.push("--max-files");
    }
    if args.max_dirs.is_some() {
        refused.push("--max-dirs");
    }
    if args.max_rounds.is_some() {
        refused.push("--max-rounds");
    }
    if args.batch_files.is_some() {
        refused.push("--batch-files");
    }
    if args.build_steps.is_some() {
        refused.push("--build-steps");
    }
    if args.build_tick_ms.is_some() {
        refused.push("--build-tick-ms");
    }
    if args.memory_stats != "off" {
        refused.push("--memory-stats");
    }
    if args.memory_stats_interval.is_some() {
        refused.push("--memory-stats-interval");
    }
    if args.backing_policy != "owned" {
        refused.push("--backing-policy");
    }
    if !args.backing_roots.is_empty() {
        refused.push("--backing-root");
    }
    if args.backing_cache_bytes != 0 {
        refused.push("--backing-cache-bytes");
    }
    if args.max_memory_bytes.is_some() {
        refused.push("--max-memory-bytes");
    }
    if args.analysis_cache_bytes.is_some() {
        refused.push("--analysis-cache-bytes");
    }
    if args.persistent_index {
        refused.push("--persistent-index");
    }
    #[cfg(debug_assertions)]
    {
        if args.lsp_trace_dir.is_some() {
            refused.push("--lsp-trace-dir");
        }
        if args.no_lsp_trace {
            refused.push("--no-lsp-trace");
        }
    }
    if refused.is_empty() {
        return Ok(());
    }
    Err(UsageError(format!(
        "`--shared` bridges to the user's running lsp-host, which owns project discovery, \
         per-session budgets, backing and tracing; these standalone native options have no \
         shared-session equivalent and are refused instead of being silently ignored: {}. \
         Configure the shared host's accounted-cache envelope with `[lsp_host] max_memory_bytes`. \
         The shared host derives workspace roots from the client's `initialize` \
         (workspaceFolders/rootUri), so remove `--project-path` and declare the editor \
         workspace instead, or drop `--shared` for a standalone session.",
        refused.join(", ")
    )))
}

/// Why the host connection ended, from either pump.
enum BridgeEnd {
    /// The client closed stdin or sent `exit`.
    ClientClosed,
    /// The client sent a frame that is not valid LSP framing.
    ClientFrameError(String),
    /// Writing a client frame to the host failed: the host is gone.
    HostWriteError(String),
    /// The host closed the connection. `initialize_answered` distinguishes a
    /// session that ended from an endpoint that never spoke LSP.
    HostClosed {
        initialize_answered: bool,
        rejection: Option<String>,
    },
    /// The host sent a frame that is not valid LSP framing.
    HostFrameError(String),
    /// The first host frame did not answer the LSP `initialize` request with a
    /// `hapx-lsp-host` result.
    HostIncompatible(String),
    /// stdout is gone, so the client is gone.
    StdoutClosed,
}

/// One stdio frame pump in each direction.
///
/// Neither thread buffers more than one message: a slow peer applies
/// backpressure through the socket and the host's own bounded queues instead of
/// growing a bridge-side backlog.
fn pump(
    client: HostClient,
    preferences: DiscoveryPreferences,
    language_mode: Option<arkts_lsp::syntax::LanguageMode>,
    resolved: &ResolvedHost,
) -> Result<()> {
    let (sender, receiver) = mpsc::channel::<BridgeEnd>();
    let (reader, writer) = client.into_split();
    // The client can end the session and the host then observes EOF (or the
    // host closes first); whoever notices first, an end the client initiated
    // must stay exit 0. The flag is set before the shutdown that wakes the host
    // pump, so the loser of that race still reports the client's outcome.
    let client_closed = Arc::new(AtomicBool::new(false));

    let host_sender = sender.clone();
    let host_client_closed = Arc::clone(&client_closed);
    thread::Builder::new()
        .name("hapx-lsp-bridge-host".to_owned())
        .spawn(move || host_to_client(reader, host_sender, host_client_closed))
        .map_err(|error| anyhow!("cannot start the lsp-host bridge reader: {error}"))?;

    let client_sender = sender.clone();
    thread::Builder::new()
        .name("hapx-lsp-bridge-client".to_owned())
        .spawn(move || {
            client_to_host(
                BufReader::new(std::io::stdin()),
                writer,
                preferences,
                language_mode,
                client_sender,
                client_closed,
            )
        })
        .map_err(|error| anyhow!("cannot start the lsp-host bridge writer: {error}"))?;

    // The first pump to finish decides the session's outcome; the other one is
    // still blocked on its peer by design and dies with the process.
    let outcome = receiver
        .recv()
        .map_err(|_| anyhow!("the lsp-host bridge stopped without an outcome"))?;
    drop(sender);
    match outcome {
        BridgeEnd::ClientClosed | BridgeEnd::StdoutClosed => Ok(()),
        BridgeEnd::ClientFrameError(error) => Err(anyhow!(
            "hapx serve lsp --shared: the client sent a frame that is not standard LSP: {error}"
        )),
        BridgeEnd::HostWriteError(error) => Err(host_closed_diagnosis(
            resolved,
            &format!("writing to the host failed ({error})"),
        )),
        BridgeEnd::HostFrameError(error) => Err(incompatible_host_diagnosis(
            resolved,
            &format!("it sent a frame that is not standard LSP ({error})"),
        )),
        BridgeEnd::HostIncompatible(reason) => Err(incompatible_host_diagnosis(resolved, &reason)),
        BridgeEnd::HostClosed {
            initialize_answered: false,
            rejection: None,
        } => Err(incompatible_host_diagnosis(
            resolved,
            "it closed the connection before answering the LSP `initialize` request",
        )),
        BridgeEnd::HostClosed {
            initialize_answered: _,
            rejection: Some(rejection),
        } => Err(anyhow!(
            "hapx serve lsp --shared: {} refused this session: {rejection}\n\
             Start (or restart) the shared host and initialize a new session:\n    {}",
            resolved.endpoint.display(),
            start_host_command(resolved)
        )),
        BridgeEnd::HostClosed {
            initialize_answered: true,
            rejection: None,
        } => Err(host_closed_diagnosis(
            resolved,
            "the host closed the connection",
        )),
    }
}

/// stdin -> host: forward client frames, translating the one `initialize`.
fn client_to_host(
    mut stdin: BufReader<std::io::Stdin>,
    mut writer: HostWriter,
    preferences: DiscoveryPreferences,
    language_mode: Option<arkts_lsp::syntax::LanguageMode>,
    sender: Sender<BridgeEnd>,
    client_closed: Arc<AtomicBool>,
) {
    let mut translated = false;
    loop {
        match arkts_lsp::server::read_message(&mut stdin) {
            Ok(Some(message)) => {
                let message = if translated {
                    message
                } else {
                    match message {
                        Message::Request(request) if request.method == "initialize" => {
                            translated = true;
                            Message::Request(translate_initialize(
                                request,
                                &preferences,
                                language_mode,
                            ))
                        }
                        other => other,
                    }
                };
                // `exit` is the client's final notification: forward it, then
                // close only this host connection so the host session ends
                // cleanly without touching other clients.
                let exiting = matches!(&message, Message::Notification(n) if n.method == "exit");
                if let Err(error) = writer.send(&message) {
                    let _ = writer.shutdown();
                    let _ = sender.send(BridgeEnd::HostWriteError(error.to_string()));
                    return;
                }
                if exiting {
                    client_closed.store(true, Ordering::SeqCst);
                    let _ = writer.shutdown();
                    let _ = sender.send(BridgeEnd::ClientClosed);
                    return;
                }
            }
            Ok(None) => {
                client_closed.store(true, Ordering::SeqCst);
                let _ = writer.shutdown();
                let _ = sender.send(BridgeEnd::ClientClosed);
                return;
            }
            Err(error) => {
                let _ = writer.shutdown();
                let _ = sender.send(BridgeEnd::ClientFrameError(error.to_string()));
                return;
            }
        }
    }
}

/// host -> stdout: validate the first frame, then forward every frame.
fn host_to_client(
    mut client: HostReader,
    sender: Sender<BridgeEnd>,
    client_closed: Arc<AtomicBool>,
) {
    let mut stdout = std::io::stdout();
    let mut first = true;
    let mut initialize_answered = false;
    let mut rejection = None;
    loop {
        match client.recv() {
            Ok(Some(message)) => {
                if first {
                    first = false;
                    match classify_first_frame(&message) {
                        FirstFrame::Compatible => initialize_answered = true,
                        FirstFrame::Rejected(reason) => {
                            initialize_answered = true;
                            rejection = Some(reason);
                        }
                        FirstFrame::Incompatible(reason) => {
                            let _ = stdout.flush();
                            let _ = sender.send(BridgeEnd::HostIncompatible(reason));
                            return;
                        }
                    }
                }
                if let Err(_error) = message.write(&mut stdout).and_then(|()| stdout.flush()) {
                    // stdout belongs to the client; a closed pipe means the
                    // client is gone, which is a normal end for this bridge.
                    let _ = sender.send(BridgeEnd::StdoutClosed);
                    return;
                }
            }
            Ok(None) => {
                // A host EOF after the client ended this connection is the
                // client's clean exit, not a host failure.
                let outcome = if client_closed.load(Ordering::SeqCst) {
                    BridgeEnd::ClientClosed
                } else {
                    BridgeEnd::HostClosed {
                        initialize_answered,
                        rejection,
                    }
                };
                let _ = sender.send(outcome);
                return;
            }
            Err(error) => {
                let _ = sender.send(BridgeEnd::HostFrameError(error.to_string()));
                return;
            }
        }
    }
}

/// The first message a compatible host sends.
enum FirstFrame {
    /// A successful `initialize` result identifying `hapx-lsp-host`.
    Compatible,
    /// A standard LSP error response, forwarded to the client as the session's
    /// failure.
    Rejected(String),
    /// Anything else: the endpoint is not a compatible hapx host.
    Incompatible(String),
}

fn classify_first_frame(message: &Message) -> FirstFrame {
    match message {
        Message::Response(response) => match &response.response_result {
            Ok(result) => {
                if result.pointer("/serverInfo/name").and_then(Value::as_str)
                    == Some("hapx-lsp-host")
                {
                    FirstFrame::Compatible
                } else {
                    FirstFrame::Incompatible(
                        "its `initialize` result does not identify `hapx-lsp-host`".to_owned(),
                    )
                }
            }
            Err(error) => FirstFrame::Rejected(format!("{} (code {})", error.message, error.code)),
        },
        Message::Notification(_) => FirstFrame::Incompatible(
            "the first frame was a notification, but LSP requires the `initialize` response first"
                .to_owned(),
        ),
        Message::Request(_) => FirstFrame::Incompatible(
            "the first frame was a request, but LSP requires the `initialize` response first"
                .to_owned(),
        ),
    }
}

/// Merge this command line's discovery preferences into the client's
/// `initialize` request.
///
/// An absent command-line preference leaves the client's frame untouched. A
/// client `initializationOptions` shape the host would reject is also left
/// untouched: rewriting it would mask the client's typo instead of letting the
/// host report it.
fn translate_initialize(
    request: Request,
    preferences: &DiscoveryPreferences,
    language_mode: Option<arkts_lsp::syntax::LanguageMode>,
) -> Request {
    if preferences.is_empty() && language_mode.is_none() {
        return request;
    }
    let Some(params) = rewrite_initialize_params(&request.params, preferences, language_mode)
    else {
        return request;
    };
    Request { params, ..request }
}

fn rewrite_initialize_params(
    params: &Value,
    preferences: &DiscoveryPreferences,
    language_mode: Option<arkts_lsp::syntax::LanguageMode>,
) -> Option<Value> {
    let client =
        DiscoveryPreferences::from_initialize_options(params.get("initializationOptions")).ok()?;
    let merged = client.over(preferences.clone());
    let mut params = params.as_object()?.clone();
    let options = params
        .entry("initializationOptions")
        .or_insert_with(|| json!({}));
    if options.is_null() {
        *options = json!({});
    }
    let options = options.as_object_mut()?;
    let hapx = options.entry("hapx").or_insert_with(|| json!({}));
    if hapx.is_null() {
        *hapx = json!({});
    }
    let hapx = hapx.as_object_mut()?;
    let mut discovery = Map::new();
    if let Some(mode) = merged.mode() {
        discovery.insert("mode".to_owned(), json!(mode.name()));
    }
    if let Some(depth) = merged.scan_depth() {
        discovery.insert("scanDepth".to_owned(), json!(depth));
    }
    if let Some(max) = merged.max_projects() {
        discovery.insert("maxProjects".to_owned(), json!(max));
    }
    hapx.insert("discovery".to_owned(), Value::Object(discovery));
    if let Some(mode) = language_mode {
        hapx.insert("languageMode".to_owned(), json!(mode.name()));
    }
    Some(Value::Object(params))
}

/// The diagnosis and exact start command for a host that is not reachable.
fn missing_host_diagnosis(
    resolved: &ResolvedHost,
    runtime: &Path,
    error: &anyhow::Error,
) -> anyhow::Error {
    let mut text = format!(
        "hapx serve lsp --shared: no lsp-host accepted a connection on {}: {error:#}\n\
         Start the shared host, then retry:\n    {}\n\
         `--shared` never starts a host and never falls back to a standalone server.",
        resolved.endpoint.display(),
        start_host_command(resolved)
    );
    // A stale record may name a different endpoint (for example a host started
    // with an explicit endpoint). Mentioning it turns a confusing ENOENT into
    // one actionable flag, without ever redirecting the connection silently.
    if let Ok(Some(record)) = read_discovery(runtime) {
        let expected = resolved
            .endpoint
            .canonical()
            .unwrap_or_else(|_| resolved.endpoint.display());
        if record.endpoint != expected {
            text.push_str(&format!(
                "\nnote: the discovery record reports a host on {}; pass `--endpoint {}` to use it",
                record.endpoint, record.endpoint
            ));
        }
    }
    anyhow!(text)
}

/// The diagnosis for a host that answered but is not a compatible hapx host.
fn incompatible_host_diagnosis(resolved: &ResolvedHost, reason: &str) -> anyhow::Error {
    anyhow!(
        "hapx serve lsp --shared: {} is not a compatible hapx lsp-host: {reason}\n\
         Start (or restart) the shared host, then retry:\n    {}",
        resolved.endpoint.display(),
        start_host_command(resolved)
    )
}

/// The diagnosis for a host connection that ended mid-session.
fn host_closed_diagnosis(resolved: &ResolvedHost, reason: &str) -> anyhow::Error {
    anyhow!(
        "hapx serve lsp --shared: the lsp-host connection ended: {reason}\n\
         The bridge does not reconnect or replay in-flight requests or unsaved documents. \
         Start (or restart) the shared host and initialize a new session:\n    {}",
        start_host_command(resolved)
    )
}

/// The exact command that binds [`ResolvedHost::endpoint`].
fn start_host_command(resolved: &ResolvedHost) -> String {
    match resolved.endpoint_source {
        SettingSource::Builtin => match resolved.transport {
            Transport::Ipc => "hapx serve lsp-host".to_owned(),
            Transport::Tcp => "hapx serve lsp-host --transport tcp".to_owned(),
        },
        SettingSource::CommandLine | SettingSource::UserConfig => {
            let endpoint = resolved
                .endpoint
                .canonical()
                .unwrap_or_else(|_| resolved.endpoint.display());
            format!("hapx serve lsp-host --endpoint {endpoint}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::endpoint::Endpoint;
    use super::*;
    use arkts_lsp::DiscoveryMode;
    use lsp_server::RequestId;

    fn initialize(params: Value) -> Request {
        Request::new(RequestId::from(1), "initialize".to_owned(), params)
    }

    fn discovery_of(request: &Request) -> Value {
        request
            .params
            .pointer("/initializationOptions/hapx/discovery")
            .cloned()
            .expect("the translated initialize carries discovery options")
    }

    #[test]
    fn command_line_discovery_wins_over_the_client_field_by_field() {
        let preferences =
            DiscoveryPreferences::new(Some(DiscoveryMode::OnDemand), Some(2), None).unwrap();
        let translated = translate_initialize(
            initialize(json!({
                "capabilities": {},
                "initializationOptions": {
                    "hapx": { "discovery": { "mode": "auto", "scanDepth": 9, "maxProjects": 4 } }
                }
            })),
            &preferences,
            None,
        );
        assert_eq!(
            discovery_of(&translated),
            json!({ "mode": "on-demand", "scanDepth": 2, "maxProjects": 4 }),
            "the command line pins the fields it names and the client fills the rest"
        );
        assert_eq!(translated.params["capabilities"], json!({}));
    }

    #[test]
    fn no_command_line_preference_leaves_the_client_frame_untouched() {
        let original = initialize(json!({
            "capabilities": {},
            "initializationOptions": { "hapx": { "discovery": { "mode": "explicit" } } }
        }));
        let translated =
            translate_initialize(original.clone(), &DiscoveryPreferences::default(), None);
        assert_eq!(translated.params, original.params);
    }

    #[test]
    fn a_client_shape_the_host_would_reject_is_not_masked() {
        // The host reports the typo; rewriting it with the command-line
        // preferences would silently accept a setting the client believed it
        // had changed.
        let original = initialize(json!({
            "capabilities": {},
            "initializationOptions": { "hapx": { "discovery": { "scanDept": 3 } } }
        }));
        let preferences =
            DiscoveryPreferences::new(Some(DiscoveryMode::Explicit), None, None).unwrap();
        let translated = translate_initialize(original.clone(), &preferences, None);
        assert_eq!(translated.params, original.params);
    }

    #[test]
    fn unrelated_initialization_options_are_preserved() {
        let preferences = DiscoveryPreferences::new(None, Some(4), None).unwrap();
        let translated = translate_initialize(
            initialize(json!({
                "capabilities": {},
                "initializationOptions": { "hapx": { "other": true }, "editor": "x" }
            })),
            &preferences,
            None,
        );
        assert_eq!(translated.params["initializationOptions"]["editor"], "x");
        assert_eq!(
            translated.params["initializationOptions"]["hapx"]["other"],
            true
        );
        assert_eq!(discovery_of(&translated), json!({ "scanDepth": 4 }));
    }

    #[test]
    fn command_line_preferences_are_injected_into_an_empty_initialize() {
        let preferences =
            DiscoveryPreferences::new(Some(DiscoveryMode::Explicit), None, Some(3)).unwrap();
        let translated = translate_initialize(
            initialize(json!({ "capabilities": {} })),
            &preferences,
            None,
        );
        assert_eq!(
            discovery_of(&translated),
            json!({ "mode": "explicit", "maxProjects": 3 })
        );
    }

    #[test]
    fn the_start_command_matches_the_resolved_endpoint() {
        let ipc = ResolvedHost {
            endpoint: Endpoint::Unix(Path::new("/tmp/x.sock").to_path_buf()),
            transport: Transport::Ipc,
            transport_source: SettingSource::Builtin,
            endpoint_source: SettingSource::Builtin,
        };
        assert_eq!(start_host_command(&ipc), "hapx serve lsp-host");

        let tcp = ResolvedHost {
            endpoint: Endpoint::Tcp("127.0.0.1:9257".parse().unwrap()),
            transport: Transport::Tcp,
            transport_source: SettingSource::Builtin,
            endpoint_source: SettingSource::Builtin,
        };
        assert_eq!(
            start_host_command(&tcp),
            "hapx serve lsp-host --transport tcp"
        );

        let configured = ResolvedHost {
            endpoint: Endpoint::Unix(Path::new("/tmp/y.sock").to_path_buf()),
            transport: Transport::Ipc,
            transport_source: SettingSource::CommandLine,
            endpoint_source: SettingSource::CommandLine,
        };
        assert_eq!(
            start_host_command(&configured),
            "hapx serve lsp-host --endpoint unix:/tmp/y.sock"
        );
    }

    /// A CLI `--lang` is carried to the shared host even when the bridge names
    /// no discovery preference, and it replaces a conflicting client value so
    /// the command line keeps its documented precedence.
    #[test]
    fn command_line_language_mode_is_forwarded_and_wins_over_the_client() {
        let original = initialize(json!({
            "capabilities": {},
            "initializationOptions": {
                "hapx": { "languageMode": "arkts" }
            }
        }));
        let translated = translate_initialize(
            original,
            &DiscoveryPreferences::default(),
            Some(arkts_lsp::syntax::LanguageMode::EtsStatic),
        );
        assert_eq!(
            translated.params["initializationOptions"]["hapx"]["languageMode"],
            "ets-static"
        );

        let untouched = initialize(json!({
            "capabilities": {},
            "initializationOptions": { "hapx": { "languageMode": "arkts" } }
        }));
        let translated =
            translate_initialize(untouched.clone(), &DiscoveryPreferences::default(), None);
        assert_eq!(translated.params, untouched.params);
    }
}
