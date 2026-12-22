// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Zed extension that connects ArkTS (HarmonyOS `*.ets`) buffers to hapx.
//!
//! The extension is deliberately thin. It has exactly one job: resolve how to
//! start `hapx serve lsp --experimental` and hand that command back to Zed.
//! Everything else — parsing, protocol framing, toolchain selection, project
//! discovery — belongs to hapx (see the editor contract in this directory's
//! README):
//!
//! - **The extension never downloads or bundles hapx.** It resolves an
//!   existing binary: `lsp.hapx.binary.path` first, then `hapx` on the shell
//!   `PATH` via [`Worktree::which`]. A release extension that shipped its own
//!   copy would immediately be older than the toolchain it must drive.
//! - **The extension never inspects the project or the toolchain.** The default
//!   argv leaves the workspace to Zed's LSP `initialize` (`workspaceFolders`,
//!   then `rootUri`/`rootPath`), and hapx discovers projects from those roots
//!   with its default `auto` policy. It deliberately does not pass
//!   `--project-path`: that flag names an exact project root, so pinning the
//!   worktree root there would fail `initialize` whenever the opened folder is
//!   not itself a HarmonyOS project. Users who want to pin a specific project
//!   or tune discovery can override `lsp.hapx.binary.arguments` (see the
//!   README). There is no plugin-side preflight: it would add a second,
//!   divergent rule on top of hapx's, and hapx already reports a broken
//!   manifest or a missing binary on stderr.
//! - **The extension never talks the LSP.** hapx `serve lsp` owns stdout; the
//!   extension only chooses the argv and the extra environment.
//!
//! User settings are read through [`LspSettings`], which Zed merges from the
//! global and per-worktree `settings.json` files. Only the standard `binary`
//! block (`path`, `arguments`, `env`) is honoured — no bespoke settings keys,
//! so users get the same configuration surface as every other Zed extension.
//! `binary.env` is additive over Zed's shell environment, and the extension
//! passes nothing by default so the inherited environment is preserved.

use std::collections::HashMap;

use zed_extension_api::{
    self as zed, settings::LspSettings, Command, Extension, LanguageServerId,
    LanguageServerInstallationStatus, Result, Worktree,
};

/// The language server id. This is the `[language_servers.<id>]` table key in
/// `extension.toml`, and the `lsp.<id>` key users write in `settings.json`.
const LANGUAGE_SERVER_ID: &str = "hapx";

/// The binary looked up on `PATH` when `lsp.hapx.binary.path` is not set.
const HAPX_BINARY: &str = "hapx";

/// The language server reported when the binary cannot be resolved.
///
/// The message is intentionally multi-line: Zed shows extension errors verbatim
/// in the language server status tooltip, so the fix should be readable there
/// without opening the README.
const MISSING_HAPX_MESSAGE: &str = "\
`hapx` was not found, so the ArkTS language server cannot start.\n\
\n\
Install hapx and make sure it runs from the login shell that started Zed \
(Zed reads PATH from your shell, not from the app bundle):\n\
\n\
    hapx --version\n\
\n\
Alternatively point this extension at a specific binary in your Zed \
settings.json:\n\
\n\
    {\n\
      \"lsp\": {\n\
        \"hapx\": {\n\
          \"binary\": { \"path\": \"/absolute/path/to/hapx\" }\n\
        }\n\
      }\n\
    }\n\
\n\
See editors/zed-arkts/README.md in the hapx repository for details.";

/// Which session the extension starts.
///
/// The default is unchanged: one in-editor native server pinned to the worktree
/// root. `shared` selects `hapx serve lsp --experimental --shared`, a stdio
/// bridge to the user's already-running `hapx serve lsp-host`; the extension
/// never starts that host itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ServerMode {
    #[default]
    Standalone,
    Shared,
}

/// `lsp.hapx.settings.launch`.
///
/// Zed's `LspSettings` only models `binary.path`/`arguments`/`env` and an
/// opaque `settings` value, so the extension's own selection lives under one
/// namespaced `launch` member instead of inventing top-level keys Zed would
/// not read. Unknown or blank members are refused: a setting the user believes
/// they changed must never be silently dropped.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct LaunchSettings {
    server: ServerMode,
    transport: Option<String>,
    endpoint: Option<String>,
}

/// Read `lsp.hapx.settings.launch`, if the user wrote one.
fn parse_launch_settings(
    settings: Option<&zed::serde_json::Value>,
) -> Result<Option<LaunchSettings>> {
    let Some(settings) = settings else {
        return Ok(None);
    };
    let Some(launch) = settings.get("launch") else {
        return Ok(None);
    };
    if launch.is_null() {
        return Ok(Some(LaunchSettings::default()));
    }
    let Some(object) = launch.as_object() else {
        return Err(
            "lsp.hapx.settings.launch must be an object with optional server, transport and \
             endpoint fields"
                .to_owned(),
        );
    };
    let mut parsed = LaunchSettings::default();
    for (key, value) in object {
        match key.as_str() {
            "server" => {
                parsed.server = match value.as_str() {
                    Some("standalone") => ServerMode::Standalone,
                    Some("shared") => ServerMode::Shared,
                    Some(other) => {
                        return Err(format!(
                            "lsp.hapx.settings.launch.server must be \"standalone\" or \"shared\"; \
                             got {other:?}"
                        ));
                    }
                    None => {
                        return Err("lsp.hapx.settings.launch.server must be a string".to_owned());
                    }
                };
            }
            "transport" => {
                let Some(text) = value.as_str() else {
                    return Err(
                        "lsp.hapx.settings.launch.transport must be \"ipc\" or \"tcp\"".to_owned(),
                    );
                };
                if !matches!(text, "ipc" | "tcp") {
                    return Err(format!(
                        "lsp.hapx.settings.launch.transport must be \"ipc\" or \"tcp\"; got {text:?}"
                    ));
                }
                parsed.transport = Some(text.to_owned());
            }
            "endpoint" => {
                let Some(text) = value.as_str() else {
                    return Err(
                        "lsp.hapx.settings.launch.endpoint must be an endpoint string".to_owned(),
                    );
                };
                let text = text.trim();
                if text.is_empty() {
                    return Err(
                        "lsp.hapx.settings.launch.endpoint must not be blank; remove it to use the \
                         resolved default"
                            .to_owned(),
                    );
                }
                parsed.endpoint = Some(text.to_owned());
            }
            other => {
                return Err(format!(
                    "lsp.hapx.settings.launch.{other} is not a launch setting; expected server, \
                     transport or endpoint"
                ));
            }
        }
    }
    Ok(Some(parsed))
}

/// The shared-host argv: the bridge, never a project pin.
///
/// `--project-path` is deliberately absent: the host derives each session's
/// workspace from Zed's `workspaceFolders`, and hapx refuses the standalone
/// option under `--shared` instead of ignoring it.
fn shared_arguments(launch: Option<&LaunchSettings>) -> Vec<String> {
    let mut args = vec![
        "serve".to_owned(),
        "lsp".to_owned(),
        "--experimental".to_owned(),
        "--shared".to_owned(),
    ];
    if let Some(launch) = launch {
        if let Some(transport) = &launch.transport {
            args.push("--transport".to_owned());
            args.push(transport.clone());
        }
        if let Some(endpoint) = &launch.endpoint {
            args.push("--endpoint".to_owned());
            args.push(endpoint.clone());
        }
    }
    args
}

/// The immutable command line derived for one worktree.
///
/// Kept separate from [`Command`] so the resolution logic is a pure function
/// that host-side unit tests can exercise without a Zed host.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LaunchPlan {
    command: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

/// The default argv: the experimental in-process native server.
///
/// `--project-path` is deliberately absent. The workspace comes from Zed's LSP
/// `initialize` (`workspaceFolders`, then `rootUri`/`rootPath`), and hapx's
/// default `auto` discovery attaches a project at the workspace root, projects
/// below it, or an enclosing project above it. Pinning `--project-path <opened
/// root>` would instead require the opened folder itself to be an exact project
/// root and make `initialize` fail for a parent workspace or module
/// subdirectory.
///
/// `--experimental` is required. The default `hapx serve lsp` remains the
/// DevEco `standardIndex.js` multi-project broker, which is a different feature
/// with different semantics; this extension pins the native backend so the
/// editor experience cannot silently change under it.
fn default_arguments() -> Vec<String> {
    vec![
        "serve".to_owned(),
        "lsp".to_owned(),
        "--experimental".to_owned(),
    ]
}

/// Resolve the binary, argv and environment for one worktree.
///
/// Precedence follows Zed's usual extension contract:
///
/// 1. `binary.path` when set and non-blank, otherwise `hapx` from `PATH`.
/// 2. `binary.arguments` when set and non-empty, otherwise the session selected
///    by `lsp.hapx.settings.launch`: `standalone` uses [`default_arguments`],
///    `shared` builds the bridge argv ([`shared_arguments`]). An explicit
///    argument list is passed through verbatim and therefore wins over the
///    launch selection, so power users can target another subcommand, pin a
///    project with `--project-path`, or add `--verbose`.
/// 3. `binary.env` entries, sorted for a deterministic command line. Nothing is
///    added by default, so Zed's shell environment is inherited unchanged.
fn plan_launch(
    configured_path: Option<String>,
    configured_arguments: Option<Vec<String>>,
    configured_env: Option<HashMap<String, String>>,
    launch: Option<LaunchSettings>,
    discovered_path: Option<String>,
) -> Result<LaunchPlan> {
    let command = match configured_path {
        Some(path) if !path.trim().is_empty() => path,
        _ => discovered_path.ok_or_else(|| MISSING_HAPX_MESSAGE.to_owned())?,
    };

    let args = match configured_arguments {
        Some(arguments) if !arguments.is_empty() => arguments,
        _ => match launch
            .as_ref()
            .map_or(ServerMode::Standalone, |launch| launch.server)
        {
            ServerMode::Standalone => {
                if launch
                    .as_ref()
                    .is_some_and(|launch| launch.transport.is_some() || launch.endpoint.is_some())
                {
                    return Err(
                        "lsp.hapx.settings.launch.transport and .endpoint select the shared host; \
                         set \"server\": \"shared\" or remove them. The default standalone session \
                         ignores neither silently."
                            .to_owned(),
                    );
                }
                default_arguments()
            }
            ServerMode::Shared => shared_arguments(launch.as_ref()),
        },
    };

    let mut env: Vec<(String, String)> = configured_env.unwrap_or_default().into_iter().collect();
    env.sort();

    Ok(LaunchPlan { command, args, env })
}

/// The extension entry point.
struct ArktsExtension;

impl Extension for ArktsExtension {
    fn new() -> Self {
        Self
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<Command> {
        if language_server_id.as_ref() != LANGUAGE_SERVER_ID {
            return Err(format!(
                "the ArkTS extension only serves the `{LANGUAGE_SERVER_ID}` language server, \
                 but Zed asked for `{language_server_id}`"
            ));
        }

        // Settings are a convenience, not a requirement: an unreadable or absent
        // settings file must not prevent the preview from starting, so a lookup
        // failure degrades to the defaults instead of failing the server.
        let settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree).ok();
        let binary = settings
            .as_ref()
            .and_then(|settings| settings.binary.as_ref());

        let launch_settings =
            match parse_launch_settings(settings.as_ref().and_then(|s| s.settings.as_ref())) {
                Ok(launch) => launch,
                Err(message) => {
                    zed::set_language_server_installation_status(
                        language_server_id,
                        &LanguageServerInstallationStatus::Failed(message.clone()),
                    );
                    return Err(message);
                }
            };

        let launch = plan_launch(
            binary.and_then(|binary| binary.path.clone()),
            binary.and_then(|binary| binary.arguments.clone()),
            binary.and_then(|binary| binary.env.clone()),
            launch_settings,
            worktree.which(HAPX_BINARY),
        );

        match launch {
            Ok(launch) => Ok(Command {
                command: launch.command,
                args: launch.args,
                env: launch.env,
            }),
            Err(message) => {
                // Surface the fix in Zed's language server UI as well as the
                // returned error; without this the editor only shows a stopped
                // server with no reason attached.
                zed::set_language_server_installation_status(
                    language_server_id,
                    &LanguageServerInstallationStatus::Failed(message.clone()),
                );
                Err(message)
            }
        }
    }
}

zed::register_extension!(ArktsExtension);

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn defaults_to_the_experimental_server_without_a_project_pin() {
        let plan = plan_launch(
            None,
            None,
            None,
            None,
            Some("/usr/local/bin/hapx".to_owned()),
        )
        .expect("the discovered binary is enough to plan a launch");

        assert_eq!(plan.command, "/usr/local/bin/hapx");
        assert_eq!(plan.args, ["serve", "lsp", "--experimental"]);
        assert!(
            !plan.args.iter().any(|arg| arg == "--project-path"),
            "the server derives its workspace from Zed's initialize params"
        );
        assert!(
            plan.env.is_empty(),
            "the extension must inherit Zed's shell environment untouched"
        );
    }

    #[test]
    fn configured_binary_overrides_the_path_lookup() {
        let plan = plan_launch(
            Some("/opt/hapx/bin/hapx".to_owned()),
            None,
            None,
            None,
            Some("/usr/local/bin/hapx".to_owned()),
        )
        .expect("an explicit path always plans");

        assert_eq!(plan.command, "/opt/hapx/bin/hapx");
    }

    #[test]
    fn blank_configured_path_falls_back_to_the_path_lookup() {
        let plan = plan_launch(
            Some("   ".to_owned()),
            None,
            None,
            None,
            Some("/usr/local/bin/hapx".to_owned()),
        )
        .expect("a blank path is not a path");

        assert_eq!(plan.command, "/usr/local/bin/hapx");
    }

    #[test]
    fn configured_arguments_replace_the_defaults_verbatim() {
        let plan = plan_launch(
            None,
            Some(vec![
                "serve".to_owned(),
                "lsp".to_owned(),
                "--verbose".to_owned(),
            ]),
            None,
            None,
            Some("/usr/local/bin/hapx".to_owned()),
        )
        .expect("the discovered binary is enough to plan a launch");

        assert_eq!(plan.args, ["serve", "lsp", "--verbose"]);
    }

    /// The default session lets the project's `arkTSVersion` declaration pick
    /// the `.ets` grammar. The extension must not pin either grammar, or the
    /// editor would silently override the project.
    #[test]
    fn the_default_arguments_leave_the_grammar_to_the_project() {
        let arguments = default_arguments();
        assert!(
            !arguments.iter().any(|argument| argument == "--lang"),
            "the default argv must not pin an .ets grammar: {arguments:?}"
        );
    }

    /// The README's static-ETS example is the editor's documented launch shape:
    /// `binary.arguments` replaces the defaults, so the documented list must
    /// already contain `serve`, `lsp` and `--experimental`. This test reads the
    /// actual README and drives the same `plan_launch` path the extension uses.
    #[test]
    fn the_documented_static_ets_arguments_are_forwarded_verbatim() {
        let readme = include_str!("../README.md");
        let line = readme
            .lines()
            .find(|line| line.contains("\"arguments\":"))
            .expect("the README documents lsp.hapx.binary.arguments");
        let start = line.find('[').expect("the documented argument array");
        let end = line.rfind(']').expect("the documented argument array ends");
        let arguments: Vec<String> = zed::serde_json::from_str(&line[start..=end])
            .expect("the documented arguments are JSON");
        assert_eq!(
            arguments,
            ["serve", "lsp", "--experimental", "--lang", "ets-static"],
            "the README example is a complete argument list"
        );

        let plan = plan_launch(
            None,
            Some(arguments.clone()),
            None,
            None,
            Some("/usr/local/bin/hapx".to_owned()),
        )
        .expect("the documented arguments plan a launch");
        assert_eq!(plan.args, arguments);
    }

    #[test]
    fn empty_configured_arguments_fall_back_to_the_defaults() {
        let plan = plan_launch(
            None,
            Some(Vec::new()),
            None,
            None,
            Some("/usr/local/bin/hapx".to_owned()),
        )
        .expect("an empty list is not an argument list");

        assert_eq!(plan.args, ["serve", "lsp", "--experimental"]);
    }

    #[test]
    fn configured_env_is_forwarded_in_a_stable_order() {
        let plan = plan_launch(
            None,
            None,
            Some(env_of(&[
                ("HAPX_CACHE_DIR", "/tmp/hapx-cache"),
                ("HAPX_DATA_DIR", "/tmp/hapx-data"),
            ])),
            None,
            Some("/usr/local/bin/hapx".to_owned()),
        )
        .expect("the discovered binary is enough to plan a launch");

        assert_eq!(
            plan.env,
            [
                ("HAPX_CACHE_DIR".to_owned(), "/tmp/hapx-cache".to_owned()),
                ("HAPX_DATA_DIR".to_owned(), "/tmp/hapx-data".to_owned()),
            ]
        );
    }

    #[test]
    fn shared_mode_uses_the_bridge_without_a_project_pin() {
        let plan = plan_launch(
            None,
            None,
            None,
            Some(LaunchSettings {
                server: ServerMode::Shared,
                transport: None,
                endpoint: None,
            }),
            Some("/usr/local/bin/hapx".to_owned()),
        )
        .expect("the shared bridge plans without a project root");

        assert_eq!(
            plan.args,
            ["serve", "lsp", "--experimental", "--shared"],
            "the host derives the workspace from Zed's workspaceFolders"
        );
    }

    #[test]
    fn shared_mode_forwards_transport_and_endpoint() {
        let plan = plan_launch(
            None,
            None,
            None,
            Some(LaunchSettings {
                server: ServerMode::Shared,
                transport: Some("tcp".to_owned()),
                endpoint: Some("tcp:127.0.0.1:9300".to_owned()),
            }),
            Some("/usr/local/bin/hapx".to_owned()),
        )
        .expect("the shared bridge plans");

        assert_eq!(
            plan.args,
            [
                "serve",
                "lsp",
                "--experimental",
                "--shared",
                "--transport",
                "tcp",
                "--endpoint",
                "tcp:127.0.0.1:9300",
            ]
        );
    }

    #[test]
    fn standalone_refuses_shared_only_settings_instead_of_ignoring_them() {
        let error = plan_launch(
            None,
            None,
            None,
            Some(LaunchSettings {
                server: ServerMode::Standalone,
                transport: Some("ipc".to_owned()),
                endpoint: None,
            }),
            Some("/usr/local/bin/hapx".to_owned()),
        )
        .expect_err("transport is meaningless in standalone mode");

        assert!(error.contains("\"server\": \"shared\""), "{error}");
    }

    #[test]
    fn an_explicit_argument_list_wins_over_the_launch_selection() {
        let plan = plan_launch(
            None,
            Some(vec!["serve".to_owned(), "lsp".to_owned()]),
            None,
            Some(LaunchSettings {
                server: ServerMode::Shared,
                transport: None,
                endpoint: None,
            }),
            Some("/usr/local/bin/hapx".to_owned()),
        )
        .expect("an explicit argv is passed through");

        assert_eq!(plan.args, ["serve", "lsp"]);
    }

    #[test]
    fn launch_settings_are_parsed_strictly() {
        let parsed = parse_launch_settings(Some(&zed::serde_json::json!({
            "launch": { "server": "shared", "transport": "ipc", "endpoint": "unix:/tmp/x.sock" }
        })))
        .expect("a valid launch block parses")
        .expect("a launch block is present");
        assert_eq!(parsed.server, ServerMode::Shared);
        assert_eq!(parsed.transport.as_deref(), Some("ipc"));
        assert_eq!(parsed.endpoint.as_deref(), Some("unix:/tmp/x.sock"));

        assert!(parse_launch_settings(Some(&zed::serde_json::json!({})))
            .unwrap()
            .is_none());
        assert!(parse_launch_settings(None).unwrap().is_none());
        for invalid in [
            zed::serde_json::json!({ "launch": { "server": "daemon" } }),
            zed::serde_json::json!({ "launch": { "transport": "udp" } }),
            zed::serde_json::json!({ "launch": { "endpoint": "   " } }),
            zed::serde_json::json!({ "launch": { "server": 1 } }),
            zed::serde_json::json!({ "launch": { "unknown": true } }),
            zed::serde_json::json!({ "launch": "shared" }),
        ] {
            assert!(
                parse_launch_settings(Some(&invalid)).is_err(),
                "must refuse {invalid}"
            );
        }
    }

    #[test]
    fn a_missing_binary_reports_an_actionable_error() {
        let error = plan_launch(None, None, None, None, None)
            .expect_err("without a binary there is nothing to launch");

        assert_eq!(error, MISSING_HAPX_MESSAGE);
        assert!(error.contains("hapx --version"));
        assert!(error.contains("binary"));
        assert!(error.contains("README.md"));
    }
}

/// The manifest and language contract, pinned against this directory's own
/// files.
///
/// Zed 1.21.0 has no headless dev-extension install, so the GUI cannot be the
/// gate that keeps the manifest honest. These tests are that gate's executable
/// half: they read the same files Zed reads and fail when the language wiring,
/// the grammar pins, or the highlight query drift.
#[cfg(test)]
mod manifest_contract {
    /// The shipped manifest.
    const EXTENSION: &str = include_str!("../extension.toml");
    /// The JSON5 language this extension declares because Zed has none.
    const JSON5_LANGUAGE: &str = include_str!("../languages/json5/config.toml");
    /// The ArkTS language this extension declares.
    const ARKTS_LANGUAGE: &str = include_str!("../languages/arkts/config.toml");
    /// The JSON5 highlight query.
    const JSON5_HIGHLIGHTS: &str = include_str!("../languages/json5/highlights.scm");

    /// The named nodes of the pinned `Joakker/tree-sitter-json5` grammar,
    /// transcribed from `src/node-types.json` at revision
    /// `248b8564567087d7866be76569b182f6dd7e14e9`.
    const JSON5_NODES: &[&str] = &[
        "array",
        "comment",
        "false",
        "file",
        "identifier",
        "member",
        "null",
        "number",
        "object",
        "string",
        "true",
    ];

    /// The anonymous tokens of the same grammar, from `src/grammar.json`.
    const JSON5_LITERALS: &[&str] = &["{", "}", "[", "]", ",", ":"];

    /// The `[language_servers.hapx]` table's `languages` list, in file order.
    fn manifest_languages() -> Vec<String> {
        let table = EXTENSION
            .split("[language_servers.hapx]")
            .nth(1)
            .expect("the hapx language-server table");
        let line = table
            .lines()
            .find(|line| line.trim_start().starts_with("languages = ["))
            .expect("a languages list");
        line.split('[')
            .nth(1)
            .expect("an opening bracket")
            .split(']')
            .next()
            .expect("a closing bracket")
            .split(',')
            .map(|item| item.trim().trim_matches('"').to_owned())
            .filter(|item| !item.is_empty())
            .collect()
    }

    /// The `rev` of `[grammars.<name>]`.
    fn manifest_grammar_rev(name: &str) -> String {
        let header = format!("[grammars.{name}]");
        let table = EXTENSION
            .split(&header)
            .nth(1)
            .unwrap_or_else(|| panic!("a {header} table"));
        table
            .lines()
            .find_map(|line| line.trim().strip_prefix("rev = "))
            .expect("a rev")
            .trim()
            .trim_matches('"')
            .to_owned()
    }

    fn is_commit_sha(text: &str) -> bool {
        text.len() == 40 && text.chars().all(|character| character.is_ascii_hexdigit())
    }

    #[test]
    fn the_language_server_serves_the_ets_and_json_families() {
        assert_eq!(
            manifest_languages(),
            ["ArkTS", "JSON5", "JSON"],
            "adding or removing a language changes what Zed routes to hapx; \
             the API-language mapping must move with it"
        );
        for (language, language_id) in [("ArkTS", "ets"), ("JSON5", "json5"), ("JSON", "json")] {
            assert!(
                EXTENSION.contains(&format!("{language} = \"{language_id}\"")),
                "{language} must send languageId {language_id}"
            );
        }
    }

    /// `.jsonc` stays on Zed's built-in `JSONC` language and is **not**
    /// attached to hapx: HarmonyOS projects have no `.jsonc`
    /// configuration requirement, so the editor's own JSONC support keeps the
    /// buffer. No extension language may claim the suffix either.
    ///
    /// Zed 1.21.0 already owns `.jsonc` through its built-in `JSONC` language
    /// (`name = "JSONC"`, `path_suffixes = ["jsonc", ...]`, read out of the
    /// shipped binary); re-declaring `jsonc` under this extension's `JSON5`
    /// language would put two candidates on one suffix, separated only by
    /// registration order.
    #[test]
    fn jsonc_stays_on_the_builtin_language_and_is_not_served_by_hapx() {
        assert!(
            !manifest_languages()
                .iter()
                .any(|language| language == "JSONC"),
            "hapx must not attach to the built-in `JSONC` language"
        );
        assert!(
            !EXTENSION.contains("JSONC = \"jsonc\""),
            "the extension must not send the `jsonc` identifier"
        );
        for (language, config) in [("ArkTS", ARKTS_LANGUAGE), ("JSON5", JSON5_LANGUAGE)] {
            let suffixes = language_config_field(config, "path_suffixes");
            assert!(
                !suffixes.contains("\"jsonc\""),
                "`{language}` must not claim `jsonc`: Zed's built-in JSONC \
                 language owns the suffix"
            );
        }
    }

    /// The value of a top-level `key = <value>` line of a language config,
    /// read from the line itself so a prose mention cannot satisfy the check.
    fn language_config_field(text: &str, key: &str) -> String {
        let prefix = format!("{key} = ");
        text.lines()
            .find_map(|line| line.trim().strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("a `{prefix}` line"))
            .trim()
            .to_owned()
    }

    #[test]
    fn a_json5_language_is_declared_because_zed_ships_none() {
        assert_eq!(language_config_field(JSON5_LANGUAGE, "name"), "\"JSON5\"");
        assert_eq!(
            language_config_field(JSON5_LANGUAGE, "grammar"),
            "\"json5\""
        );
        // The whole point: `.json5` is the HarmonyOS configuration suffix, and
        // Zed's built-in JSON/JSONC languages do not list it. Read from the
        // `path_suffixes` line, so the prose above the table cannot satisfy it.
        assert_eq!(
            language_config_field(JSON5_LANGUAGE, "path_suffixes"),
            "[\"json5\"]"
        );
    }

    #[test]
    fn every_grammar_is_pinned_to_a_commit() {
        for grammar in ["arkts", "json5"] {
            let rev = manifest_grammar_rev(grammar);
            assert!(
                is_commit_sha(&rev),
                "[grammars.{grammar}] rev {rev} is not a 40-hex commit; a branch or tag \
                 can move the grammar under the extension"
            );
        }
        assert!(
            EXTENSION.contains("https://github.com/Joakker/tree-sitter-json5.git"),
            "the JSON5 grammar's provenance must be recorded"
        );
    }

    #[test]
    fn the_json5_highlight_query_only_names_declared_nodes() {
        let mut heads: Vec<String> = Vec::new();
        let mut literals: Vec<String> = Vec::new();
        let mut chars = JSON5_HIGHLIGHTS.chars().peekable();
        while let Some(character) = chars.next() {
            match character {
                ';' => {
                    for next in chars.by_ref() {
                        if next == '\n' {
                            break;
                        }
                    }
                }
                '"' => {
                    let mut literal = String::new();
                    for next in chars.by_ref() {
                        if next == '"' {
                            break;
                        }
                        literal.push(next);
                    }
                    literals.push(literal);
                }
                '(' => {
                    let mut head = String::new();
                    for next in chars.by_ref() {
                        if next.is_ascii_alphanumeric() || next == '_' || next == '.' {
                            head.push(next);
                        } else {
                            break;
                        }
                    }
                    if !head.is_empty() {
                        heads.push(head);
                    }
                }
                _ => {}
            }
        }
        assert!(
            !heads.is_empty() && !literals.is_empty(),
            "the query is empty"
        );
        for head in &heads {
            assert!(
                JSON5_NODES.contains(&head.as_str()),
                "the query names node `{head}`, which the pinned grammar does not declare; \
                 tree-sitter fails to compile such a query, so highlighting would break"
            );
        }
        for literal in &literals {
            assert!(
                JSON5_LITERALS.contains(&literal.as_str()),
                "the query names literal `{literal}`, which the pinned grammar does not declare"
            );
        }
    }
}
