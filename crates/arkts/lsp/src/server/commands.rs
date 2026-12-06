//! The `workspace/executeCommand` surface: command ids and their argument
//! schema.
//!
//! One definition, consumed by the capability advertisement, the request
//! handler, the multi-project broker and the coverage catalog. A command id or
//! argument shape spelled a second time is a routing bug waiting to happen: the
//! broker would accept arguments the backend rejects, or advertise a command no
//! backend serves.
//!
//! # `arkts.reloadProject` and `arkts.unloadProject`
//!
//! Both commands take `arguments` absent, empty, or exactly one object
//! `{ "uri": <file URI> }`. The URI is the owning project the caller wants
//! reloaded or unloaded; a session with one attached project may omit it.
//! More than one argument, a non-object argument, a non-string `uri`, or an
//! empty `uri` is refused with `InvalidParams` by the handler and the broker
//! rather than guessed at.
//!
//! `arkts.reloadProject` re-discovers and reloads an attached project, and is
//! also the **resume** entry for a root explicitly unloaded in this session:
//! the same owner hint removes the pause and loads the project again. Keeping
//! one command for "make this project current" means a client cannot reload a
//! paused root through one path and leave the pause behind through another.
//!
//! `arkts.unloadProject` removes the slot, its private data and its references;
//! the root stays present in the discovery report but is marked paused, so a
//! later file request does not silently reload it. The response is the
//! `UnloadReport` shape documented in `docs/arkts-lsp.md`: root,
//! alreadyUnloaded, releasedContexts, migratedDocuments, remainingContexts and
//! the current shared-input/shared-SDK counters.

use serde_json::Value;

/// The standard LSP request that carries a server-defined command.
pub const EXECUTE_COMMAND_METHOD: &str = "workspace/executeCommand";

/// The command that explicitly re-discovers the project and republishes its
/// inputs without restarting the session. It is also the resume entry for a
/// root unloaded in this session.
pub const RELOAD_PROJECT: &str = "arkts.reloadProject";

/// The command that explicitly unloads one project slot and releases the
/// project's private data while keeping its peers serving.
pub const UNLOAD_PROJECT: &str = "arkts.unloadProject";

/// The command ids a session advertises through `executeCommandProvider`.
pub const COMMANDS: &[&str] = &[RELOAD_PROJECT, UNLOAD_PROJECT];

/// The parsed arguments of one project command (`arkts.reloadProject` or
/// `arkts.unloadProject`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReloadProjectArguments {
    /// The file or workspace URI naming the project to reload or unload.
    ///
    /// `None` is the single-project form: the session has one project, so no
    /// owner hint is needed. A broker with several owners accepts it only when
    /// exactly one backend advertises the command.
    pub uri: Option<String>,
}

/// Why an argument list cannot be a project command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidCommandArguments {
    message: String,
}

impl InvalidCommandArguments {
    /// The client-facing explanation, suitable for an `InvalidParams` error.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for InvalidCommandArguments {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for InvalidCommandArguments {}

const AT_MOST_ONE: &str =
    "`{command}` accepts at most one argument: an object with an optional `uri`";
const NOT_AN_OBJECT: &str = "`{command}` arguments must be a JSON object with an optional `uri`";
const URI_NOT_A_STRING: &str = "`{command}` argument `uri` must be a non-empty string";

fn invalid(command: &str, template: &'static str) -> InvalidCommandArguments {
    InvalidCommandArguments {
        message: template.replace("{command}", command),
    }
}

/// Parse the `arguments` array of one `arkts.reloadProject` command.
///
/// The schema is closed in the sense that matters for routing: the owner hint
/// can only come from the first argument's `uri`, never from an arbitrary JSON
/// string the broker would have to guess about.
pub fn parse_reload_project_arguments(
    arguments: &[Value],
) -> Result<ReloadProjectArguments, InvalidCommandArguments> {
    parse_project_arguments(arguments, RELOAD_PROJECT)
}

/// Parse the `arguments` array of one `arkts.unloadProject` command.
///
/// The argument schema is deliberately identical to [`RELOAD_PROJECT`]: a
/// client that learned the owner-hint shape for one project command already
/// knows the other, and the handler resolves the same URI against the same
/// loaded/paused roots.
pub fn parse_unload_project_arguments(
    arguments: &[Value],
) -> Result<ReloadProjectArguments, InvalidCommandArguments> {
    parse_project_arguments(arguments, UNLOAD_PROJECT)
}

fn parse_project_arguments(
    arguments: &[Value],
    command: &str,
) -> Result<ReloadProjectArguments, InvalidCommandArguments> {
    match arguments {
        [] => Ok(ReloadProjectArguments::default()),
        [only] => {
            let object = only
                .as_object()
                .ok_or_else(|| invalid(command, NOT_AN_OBJECT))?;
            match object.get("uri") {
                None => Ok(ReloadProjectArguments::default()),
                Some(Value::String(uri)) if !uri.is_empty() => Ok(ReloadProjectArguments {
                    uri: Some(uri.clone()),
                }),
                Some(_) => Err(invalid(command, URI_NOT_A_STRING)),
            }
        }
        _ => Err(invalid(command, AT_MOST_ONE)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_absent_or_empty_argument_list_is_the_single_project_form() {
        assert_eq!(
            parse_reload_project_arguments(&[]),
            Ok(ReloadProjectArguments::default())
        );
        assert_eq!(
            parse_reload_project_arguments(&[json!({})]),
            Ok(ReloadProjectArguments::default())
        );
    }

    #[test]
    fn the_first_object_uri_is_the_owner_hint() {
        assert_eq!(
            parse_reload_project_arguments(&[json!({ "uri": "file:///project/entry.ets" })]),
            Ok(ReloadProjectArguments {
                uri: Some("file:///project/entry.ets".to_string()),
            })
        );
    }

    #[test]
    fn extra_argument_fields_are_not_a_routing_signal() {
        assert_eq!(
            parse_reload_project_arguments(&[json!({
                "uri": "file:///project/entry.ets",
                "note": "ignored"
            })]),
            Ok(ReloadProjectArguments {
                uri: Some("file:///project/entry.ets".to_string()),
            })
        );
    }

    #[test]
    fn malformed_arguments_are_refused_rather_than_guessed() {
        for arguments in [
            vec![json!("file:///project/entry.ets")],
            vec![json!({ "uri": 7 })],
            vec![json!({ "uri": null })],
            vec![json!({ "uri": "" })],
            vec![json!({}), json!({})],
        ] {
            assert!(
                parse_reload_project_arguments(&arguments).is_err(),
                "{arguments:?} must be refused"
            );
            assert!(
                parse_unload_project_arguments(&arguments).is_err(),
                "unload shares the closed schema: {arguments:?}"
            );
        }
    }

    /// The unload command is advertised beside reload, and its refusals name
    /// the command the client actually sent rather than the other one.
    #[test]
    fn unload_is_advertised_and_shares_the_owner_hint_schema() {
        assert_eq!(COMMANDS, &[RELOAD_PROJECT, UNLOAD_PROJECT]);
        assert_eq!(
            parse_unload_project_arguments(&[]),
            Ok(ReloadProjectArguments::default())
        );
        assert_eq!(
            parse_unload_project_arguments(&[json!({ "uri": "file:///project/entry.ets" })]),
            Ok(ReloadProjectArguments {
                uri: Some("file:///project/entry.ets".to_string()),
            })
        );
        let error = parse_unload_project_arguments(&[json!({ "uri": 7 })])
            .expect_err("a non-string uri is refused");
        assert!(
            error.message().contains(UNLOAD_PROJECT),
            "the refusal names the command: {error}"
        );
        assert!(
            !error.message().contains(RELOAD_PROJECT),
            "the refusal does not name the other command: {error}"
        );
    }
}
