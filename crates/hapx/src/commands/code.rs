// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx code`: the thin clap adapter for the file-position query contract.
//!
//! Every rule lives in [`crate::code`]: this module only parses the four
//! subcommands, compiles the shared `--json`/`--jq` options before work starts,
//! installs the cooperative interrupt, and forwards the one rendering outcome.
//! A discovery or validation failure returns a [`crate::output::UsageError`]
//! (exit `2`); a completed query with an unsupported/failed backend writes its
//! versioned document and exits through the query status.

use std::{io::Write as _, path::PathBuf, time::Duration};

use anyhow::Result;
use arkts_lsp::{
    analysis::{SymbolIndexLimits, SymbolKind, SymbolScope, SymbolScopeSet},
    features::rename::InvalidRename,
};
use clap::{Args, Subcommand};

use crate::{
    cli::JsonArgs,
    code::{self, NameQuery, QueryKind, QueryRequest, QueryTarget, ScalarPosition},
    context::Context,
    interrupt,
    output::{self, JsonOutput, UsageError},
};

pub(crate) fn handle(args: CodeArgs, context: &Context) -> Result<()> {
    let (mut request, json_args) = args.into_request()?;
    request.language_mode = context.language_mode;
    let json = JsonOutput::new(
        code::JSON_FIELDS,
        json_args.json,
        json_args.jq.clone(),
        "code",
    )?;
    interrupt::install();
    let outcome = code::run(request, context, json.as_ref());
    interrupt::restore();
    let outcome = outcome?;
    output::write_stdout(&outcome.stdout)?;
    if std::io::stdout().flush().is_err() {
        output::error(format_args!("cannot write the code query result"));
        crate::perf::exit_process(3);
    }
    if outcome.exit != 0 {
        crate::perf::exit_process(outcome.exit);
    }
    Ok(())
}

#[derive(Args, Debug)]
pub struct CodeArgs {
    #[command(subcommand)]
    pub command: CodeCommand,
}

impl CodeArgs {
    fn into_request(self) -> Result<(QueryRequest, JsonArgs)> {
        match self.command {
            CodeCommand::Hover(args) => args.into_request(QueryKind::Hover, true),
            CodeCommand::Definition(args) => args.into_request(QueryKind::Definition, true),
            CodeCommand::References(args) => {
                let include_declaration = !args.exclude_declaration;
                args.position
                    .into_request(QueryKind::References, include_declaration)
            }
            CodeCommand::Symbols(args) => {
                let file = args.file;
                Ok(args
                    .common
                    .into_request(QueryKind::Symbols, QueryTarget::File { file }, true))
            }
            CodeCommand::Symbol(args) => Ok(args.into_request()),
            CodeCommand::Completion(args) => Ok(args.into_request()),
            CodeCommand::Rename(args) => args.into_request(),
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum CodeCommand {
    /// Show the type/documentation at a file position
    Hover(PositionArgs),
    /// Resolve the declaration at a file position
    Definition(PositionArgs),
    /// List the references to the symbol at a file position
    References(ReferencesArgs),
    /// Outline the symbols declared in a file
    Symbols(SymbolsArgs),
    /// Search project declarations by name
    Symbol(SymbolArgs),
    /// List completion candidates and their read-only edit plans at a position
    Completion(CompletionArgs),
    /// Print a read-only rename plan; nothing is written
    Rename(RenameArgs),
}

#[derive(Args, Debug)]
pub struct CommonArgs {
    /// HarmonyOS project root; defaults to discovery from the target file
    #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
    pub project_path: Option<PathBuf>,

    /// Query the native analysis instead of starting a DevEco session; with
    /// --experimental, a query the shared host serves may be answered by the
    /// running `hapx serve lsp-host` when its project/SDK/toolchain
    /// configuration matches this invocation. Required for `--symbol`, whose
    /// resolution and query share one snapshot
    #[arg(long)]
    pub experimental: bool,

    /// Execute independently: never probe for or connect to the user-global
    /// lsp-host, create one, or reuse another session
    #[arg(long)]
    pub standalone: bool,

    /// Read the target file's content from stdin as this invocation's one-shot
    /// overlay; the disk file and any editor buffer are never modified or read
    #[arg(long)]
    pub content_stdin: bool,

    /// SDK declaration root for --experimental (the directory containing
    /// `openharmony` or `harmonyos`); an explicit SDK selection is
    /// standalone-only, because a shared host answers with its own toolchain
    #[arg(
        long,
        value_name = "DIR",
        value_hint = clap::ValueHint::DirPath,
        requires = "experimental"
    )]
    pub sdk_root: Option<PathBuf>,

    /// Bound for one query, in milliseconds
    #[arg(long, value_name = "N", default_value_t = 10_000, value_parser = positive_u64)]
    pub timeout_ms: u64,

    /// Bound for the DevEco project-ready notification, in milliseconds
    /// (0 disables the wait)
    #[arg(long, value_name = "N", default_value_t = 30_000, value_parser = nonnegative_u64)]
    pub ready_timeout_ms: u64,

    /// Bound for the DevEco initialize handshake, in milliseconds
    #[arg(long, value_name = "N", default_value_t = 60_000, value_parser = positive_u64)]
    pub initialize_timeout_ms: u64,

    #[command(flatten)]
    pub json: JsonArgs,
}

impl CommonArgs {
    fn into_request(
        self,
        kind: QueryKind,
        target: QueryTarget,
        include_declaration: bool,
    ) -> (QueryRequest, JsonArgs) {
        let request = QueryRequest {
            kind,
            target,
            project_path: self.project_path,
            experimental: self.experimental,
            standalone: self.standalone,
            content_stdin: self.content_stdin,
            sdk_root: self.sdk_root,
            timeout: Duration::from_millis(self.timeout_ms),
            ready_timeout: Duration::from_millis(self.ready_timeout_ms),
            initialize_timeout: Duration::from_millis(self.initialize_timeout_ms),
            include_declaration,
            new_name: None,
            language_mode: None,
        };
        (request, self.json)
    }
}

#[derive(Args, Debug)]
pub struct PositionArgs {
    #[command(flatten)]
    pub common: CommonArgs,

    /// Source file to query; required unless --symbol names the target
    #[arg(
        value_name = "FILE",
        value_hint = clap::ValueHint::FilePath,
        required_unless_present = "symbol",
        conflicts_with = "symbol"
    )]
    pub file: Option<PathBuf>,

    /// 1-based LINE:COL; COL counts Unicode scalar values
    #[arg(
        long,
        value_name = "LINE:COL",
        value_parser = parse_at,
        requires = "file",
        conflicts_with = "symbol"
    )]
    pub at: Option<ScalarPosition>,

    #[command(flatten)]
    pub symbol: SymbolTargetArgs,
}

impl PositionArgs {
    fn into_request(
        self,
        kind: QueryKind,
        include_declaration: bool,
    ) -> Result<(QueryRequest, JsonArgs)> {
        self.symbol.validate()?;
        let target = match self.symbol.symbol.clone() {
            Some(name) => QueryTarget::Name(self.symbol.into_name_query(name)),
            None => {
                let file = self.file.ok_or_else(|| {
                    UsageError(format!(
                        "`hapx code {kind}` needs FILE and --at LINE:COL, or --symbol NAME"
                    ))
                })?;
                let at = self.at.ok_or_else(|| {
                    UsageError(format!(
                        "`hapx code {kind}` needs --at LINE:COL (or --symbol NAME)"
                    ))
                })?;
                QueryTarget::Position { file, at }
            }
        };
        Ok(self.common.into_request(kind, target, include_declaration))
    }
}

/// The `--symbol` target and the declaration-index constraints shared with
/// `hapx code symbol`. Every constraint requires `--symbol`; a name target is
/// exact-only (there is no fuzzy operation target).
#[derive(Args, Debug)]
pub struct SymbolTargetArgs {
    /// Resolve one declaration by name instead of FILE + --at; exact matching,
    /// owner-qualified names included. Requires --experimental: the resolution
    /// and the query read the same in-process analysis snapshot.
    #[arg(long, value_name = "NAME", conflicts_with = "content_stdin")]
    pub symbol: Option<String>,

    /// Restrict the name search to one file; also exposes that file's
    /// function-local declarations
    #[arg(
        long = "file",
        value_name = "FILE",
        value_hint = clap::ValueHint::FilePath
    )]
    pub symbol_file: Option<PathBuf>,

    /// Restrict the name search to one project module
    #[arg(long = "module", value_name = "MODULE")]
    pub symbol_module: Option<String>,

    /// Restrict to declaration kinds (repeatable or comma-separated)
    #[arg(
        long = "kind",
        value_name = "KIND",
        value_delimiter = ',',
        value_parser = parse_kind
    )]
    pub symbol_kind: Vec<SymbolKind>,

    /// Restrict to declarations owned by this declaration (`User`,
    /// `User.method`)
    #[arg(long = "owner", value_name = "OWNER")]
    pub symbol_owner: Option<String>,

    /// Declaration scopes to search (repeatable or comma-separated): project,
    /// dependency, sdk; defaults to project source
    #[arg(
        long = "scope",
        value_name = "SCOPE",
        value_delimiter = ',',
        value_parser = parse_scope
    )]
    pub symbol_scope: Vec<SymbolScope>,

    /// Maximum candidate files one index build may read (default 8192)
    #[arg(
        long = "max-files",
        value_name = "N",
        value_parser = positive_u64
    )]
    pub symbol_max_files: Option<u64>,

    /// Maximum declarations one index build may retain (default 262144)
    #[arg(
        long = "max-symbols",
        value_name = "N",
        value_parser = positive_u64
    )]
    pub symbol_max_symbols: Option<u64>,
}

impl SymbolTargetArgs {
    /// A constraint without `--symbol` would be silently ignored, so refuse it
    /// with the flag the caller has to add.
    fn validate(&self) -> Result<(), UsageError> {
        if self.symbol.is_some() {
            return Ok(());
        }
        let used = [
            (self.symbol_file.is_some(), "--file"),
            (self.symbol_module.is_some(), "--module"),
            (!self.symbol_kind.is_empty(), "--kind"),
            (self.symbol_owner.is_some(), "--owner"),
            (!self.symbol_scope.is_empty(), "--scope"),
            (self.symbol_max_files.is_some(), "--max-files"),
            (self.symbol_max_symbols.is_some(), "--max-symbols"),
        ];
        match used.into_iter().find(|(used, _)| *used) {
            Some((_, name)) => Err(UsageError(format!("{name} requires --symbol NAME"))),
            None => Ok(()),
        }
    }

    fn into_name_query(self, name: String) -> NameQuery {
        NameQuery {
            name,
            // A name target is an operation target: fuzzy matching could pick
            // a declaration the caller did not name, so it is not exposed.
            fuzzy: false,
            kinds: self.symbol_kind,
            file: self.symbol_file,
            module: self.symbol_module,
            owner: self.symbol_owner,
            scopes: scopes_of(&self.symbol_scope),
            limits: SymbolIndexLimits {
                max_files: self
                    .symbol_max_files
                    .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
                    .unwrap_or(SymbolIndexLimits::DEFAULT_MAX_FILES),
                max_symbols: self
                    .symbol_max_symbols
                    .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
                    .unwrap_or(SymbolIndexLimits::DEFAULT_MAX_SYMBOLS),
            },
        }
    }
}

/// `hapx code completion FILE --at LINE:COL`: completion candidates and their
/// read-only plans. A name target is deliberately absent: a completion without
/// its caret context cannot name one candidate.
#[derive(Args, Debug)]
pub struct CompletionArgs {
    #[command(flatten)]
    pub common: CommonArgs,

    /// Source file whose completion is requested
    #[arg(value_name = "FILE", value_hint = clap::ValueHint::FilePath)]
    pub file: PathBuf,

    /// 1-based LINE:COL; COL counts Unicode scalar values
    #[arg(
        long,
        value_name = "LINE:COL",
        value_parser = parse_at,
        requires = "file"
    )]
    pub at: ScalarPosition,
}

impl CompletionArgs {
    fn into_request(self) -> (QueryRequest, JsonArgs) {
        let target = QueryTarget::Position {
            file: self.file,
            at: self.at,
        };
        self.common
            .into_request(QueryKind::Completion, target, false)
    }
}

/// `hapx code rename`: a position or one unique declaration name plus the new
/// identifier. The command prints the plan and never writes a file.
#[derive(Args, Debug)]
pub struct RenameArgs {
    #[command(flatten)]
    pub position: PositionArgs,

    /// The replacement identifier
    #[arg(long, value_name = "NAME")]
    pub new_name: String,
}

impl RenameArgs {
    fn into_request(self) -> Result<(QueryRequest, JsonArgs)> {
        InvalidRename::validate(&self.new_name).map_err(|error| UsageError(error.0))?;
        let (mut request, json) = self.position.into_request(QueryKind::Rename, false)?;
        request.new_name = Some(self.new_name);
        Ok((request, json))
    }
}

#[derive(Args, Debug)]
pub struct ReferencesArgs {
    #[command(flatten)]
    pub position: PositionArgs,

    /// Exclude the declaration from the reference list (it is included by
    /// default)
    #[arg(long)]
    pub exclude_declaration: bool,
}

#[derive(Args, Debug)]
pub struct SymbolsArgs {
    #[command(flatten)]
    pub common: CommonArgs,

    /// Source file to outline
    #[arg(value_name = "FILE", value_hint = clap::ValueHint::FilePath)]
    pub file: PathBuf,
}

/// `hapx code symbol`: one name query over the analysis-owned declaration
/// index. It always executes in process; the position-query backend switch does
/// not apply.
#[derive(Args, Debug)]
pub struct SymbolArgs {
    /// Declaration name; `User.name` resolves a class/namespace member and
    /// `helper.local` a function-scoped declaration
    #[arg(value_name = "NAME")]
    pub name: String,

    /// Restrict to declaration kinds (repeatable or comma-separated): class,
    /// interface, function/method, const, let, var, field, enum, enum-member,
    /// struct, annotation, type, namespace, module, parameter, type-parameter
    #[arg(long, value_name = "KIND", value_delimiter = ',', value_parser = parse_kind)]
    pub kind: Vec<SymbolKind>,

    /// Restrict to one file; also exposes that file's function-local
    /// declarations (they are hidden from a bare project-wide query)
    #[arg(long, value_name = "FILE", value_hint = clap::ValueHint::FilePath)]
    pub file: Option<PathBuf>,

    /// Restrict to one project module
    #[arg(long, value_name = "MODULE")]
    pub module: Option<String>,

    /// Restrict to declarations owned by this declaration (`User`,
    /// `User.method`)
    #[arg(long, value_name = "OWNER")]
    pub owner: Option<String>,

    /// Declaration scopes to search (repeatable or comma-separated): project,
    /// dependency, sdk; defaults to project source
    #[arg(long, value_name = "SCOPE", value_delimiter = ',', value_parser = parse_scope)]
    pub scope: Vec<SymbolScope>,

    /// Enable case-insensitive substring matching instead of exact matching
    #[arg(long)]
    pub fuzzy: bool,

    /// HarmonyOS project root; defaults to discovery from the working directory
    #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
    pub project_path: Option<PathBuf>,

    /// SDK declaration root (the directory containing `openharmony` or
    /// `harmonyos`); otherwise the selected toolchain's SDK
    #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
    pub sdk_root: Option<PathBuf>,

    /// Bound for the index build, in milliseconds
    #[arg(long, value_name = "N", default_value_t = 10_000, value_parser = positive_u64)]
    pub timeout_ms: u64,

    /// Maximum candidate files one index build may read; exceeding it is an
    /// incomplete result, not an empty project
    #[arg(long, value_name = "N", default_value_t = SymbolIndexLimits::DEFAULT_MAX_FILES as u64, value_parser = positive_u64)]
    pub max_files: u64,

    /// Maximum declarations one index build may retain; exceeding it is an
    /// incomplete result, not an empty project
    #[arg(long, value_name = "N", default_value_t = SymbolIndexLimits::DEFAULT_MAX_SYMBOLS as u64, value_parser = positive_u64)]
    pub max_symbols: u64,

    #[command(flatten)]
    pub json: JsonArgs,
}

impl SymbolArgs {
    fn into_request(self) -> (QueryRequest, JsonArgs) {
        let target = QueryTarget::Name(NameQuery {
            name: self.name,
            fuzzy: self.fuzzy,
            kinds: self.kind,
            file: self.file,
            module: self.module,
            owner: self.owner,
            scopes: scopes_of(&self.scope),
            limits: SymbolIndexLimits {
                max_files: usize::try_from(self.max_files).unwrap_or(usize::MAX),
                max_symbols: usize::try_from(self.max_symbols).unwrap_or(usize::MAX),
            },
        });
        let request = QueryRequest {
            kind: QueryKind::Symbol,
            target,
            project_path: self.project_path,
            // The name query is always the in-process declaration index.
            experimental: true,
            standalone: true,
            content_stdin: false,
            sdk_root: self.sdk_root,
            timeout: Duration::from_millis(self.timeout_ms),
            ready_timeout: Duration::from_millis(30_000),
            initialize_timeout: Duration::from_millis(60_000),
            include_declaration: false,
            new_name: None,
            language_mode: None,
        };
        (request, self.json)
    }
}

/// The scope set one name query searches: an empty list is the documented
/// project-source default.
fn scopes_of(scopes: &[SymbolScope]) -> SymbolScopeSet {
    if scopes.is_empty() {
        return SymbolScopeSet::default();
    }
    SymbolScopeSet {
        project: scopes.contains(&SymbolScope::Project),
        dependency: scopes.contains(&SymbolScope::Dependency),
        sdk: scopes.contains(&SymbolScope::Sdk),
    }
}

fn parse_at(raw: &str) -> std::result::Result<ScalarPosition, String> {
    ScalarPosition::parse(raw)
}

fn parse_kind(raw: &str) -> std::result::Result<SymbolKind, String> {
    SymbolKind::from_name(raw).ok_or_else(|| {
        format!(
            "unknown symbol kind {raw:?}; expected class, interface, function, const, let, var,              field, enum, enum-member, struct, annotation, type, namespace, module, parameter or              type-parameter"
        )
    })
}

fn parse_scope(raw: &str) -> std::result::Result<SymbolScope, String> {
    SymbolScope::from_name(raw)
        .ok_or_else(|| format!("unknown scope {raw:?}; expected project, dependency or sdk"))
}

fn positive_u64(raw: &str) -> std::result::Result<u64, String> {
    raw.parse::<u64>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| format!("expected a positive integer, got {raw:?}"))
}

fn nonnegative_u64(raw: &str) -> std::result::Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|_| format!("expected a non-negative integer, got {raw:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser, Debug)]
    #[command(name = "hapx")]
    struct TestCli {
        #[command(subcommand)]
        command: TestCommand,
    }

    #[derive(Subcommand, Debug)]
    enum TestCommand {
        Code(CodeArgs),
    }

    fn parse_hover(args: &[&str]) -> PositionArgs {
        let mut argv = vec!["hapx", "code", "hover"];
        argv.extend_from_slice(args);
        let cli = TestCli::try_parse_from(argv).unwrap();
        let TestCommand::Code(args) = cli.command;
        let CodeCommand::Hover(args) = args.command else {
            panic!("expected hover");
        };
        args
    }

    #[test]
    fn hover_requires_a_position_and_parses_it_as_one_based() {
        let args = parse_hover(&["entry/Index.ets", "--at", "3:14"]);
        let at = args.at.unwrap();
        assert_eq!(at.line, 3);
        assert_eq!(at.column, 14);
        let (request, _) = args.into_request(QueryKind::Hover, true).unwrap();
        assert!(matches!(request.target, QueryTarget::Position { .. }));
    }

    #[test]
    fn symbols_have_no_position_and_stdin_is_a_boolean_switch() {
        let cli = TestCli::try_parse_from([
            "hapx",
            "code",
            "symbols",
            "entry/Index.ets",
            "--content-stdin",
            "--experimental",
        ])
        .unwrap();
        let TestCommand::Code(args) = cli.command;
        let CodeCommand::Symbols(args) = args.command else {
            panic!("expected symbols");
        };
        assert!(args.common.content_stdin);
        assert!(args.common.experimental);
        assert!(args.common.sdk_root.is_none());
    }

    #[test]
    fn a_missing_or_zero_position_is_refused_before_dispatch() {
        for at in ["3", "0:1", "1:0", "a:b"] {
            assert!(
                TestCli::try_parse_from(["hapx", "code", "hover", "entry/Index.ets", "--at", at])
                    .is_err(),
                "{at:?}"
            );
        }
        let missing = parse_hover(&["entry/Index.ets"]);
        assert!(missing.into_request(QueryKind::Hover, true).is_err());
    }

    #[test]
    fn a_symbol_target_is_exclusive_with_the_file_and_position_form() {
        for argv in [
            vec!["entry/Index.ets", "--at", "1:1", "--symbol", "User"],
            vec!["entry/Index.ets", "--symbol", "User"],
            vec!["--symbol", "User", "--at", "1:1"],
        ] {
            let mut full = vec!["hapx", "code", "hover"];
            full.extend(argv.iter().copied());
            assert!(TestCli::try_parse_from(full).is_err(), "{argv:?}");
        }
        assert!(
            TestCli::try_parse_from([
                "hapx",
                "code",
                "hover",
                "--symbol",
                "User",
                "--content-stdin"
            ])
            .is_err(),
            "a name target has no stdin overlay"
        );
    }

    #[test]
    fn symbol_constraints_require_the_symbol_target() {
        for constraint in [
            vec!["--kind", "class"],
            vec!["--file", "entry/Index.ets"],
            vec!["--module", "entry"],
            vec!["--owner", "User"],
            vec!["--scope", "project"],
            vec!["--max-files", "10"],
            vec!["--max-symbols", "10"],
        ] {
            let mut argv = vec!["hapx", "code", "hover", "entry/Index.ets", "--at", "1:1"];
            argv.extend(constraint.iter().copied());
            let cli = TestCli::try_parse_from(argv).unwrap();
            let TestCommand::Code(args) = cli.command;
            let CodeCommand::Hover(args) = args.command else {
                panic!("expected hover");
            };
            assert!(
                args.into_request(QueryKind::Hover, true).is_err(),
                "{constraint:?}"
            );
        }
    }

    #[test]
    fn a_symbol_target_carries_the_shared_name_constraints() {
        let args = parse_hover(&[
            "--symbol",
            "User.name",
            "--kind",
            "field",
            "--file",
            "entry/Index.ets",
            "--module",
            "entry",
            "--owner",
            "User",
            "--scope",
            "project,sdk",
            "--max-files",
            "10",
            "--max-symbols",
            "20",
            "--experimental",
        ]);
        let (request, _) = args.into_request(QueryKind::Hover, true).unwrap();
        let QueryTarget::Name(name) = request.target else {
            panic!("expected a name target");
        };
        assert_eq!(name.name, "User.name");
        assert!(!name.fuzzy);
        assert_eq!(name.kinds, vec![SymbolKind::Field]);
        assert_eq!(name.module.as_deref(), Some("entry"));
        assert_eq!(name.owner.as_deref(), Some("User"));
        assert!(name.file.is_some());
        assert!(name.scopes.project);
        assert!(name.scopes.sdk);
        assert_eq!(name.limits.max_files, 10);
        assert_eq!(name.limits.max_symbols, 20);
        assert!(request.experimental);
    }

    #[test]
    fn completion_requires_a_file_position_and_has_no_name_target() {
        let cli = TestCli::try_parse_from([
            "hapx",
            "code",
            "completion",
            "entry/Index.ets",
            "--at",
            "2:14",
        ])
        .unwrap();
        let TestCommand::Code(args) = cli.command;
        let CodeCommand::Completion(args) = args.command else {
            panic!("expected completion");
        };
        let (request, _) = args.into_request();
        assert!(matches!(request.target, QueryTarget::Position { .. }));
        assert_eq!(request.kind, QueryKind::Completion);
        assert!(request.new_name.is_none());
        assert!(
            TestCli::try_parse_from([
                "hapx",
                "code",
                "completion",
                "--symbol",
                "User",
                "--at",
                "2:14"
            ])
            .is_err()
        );
    }

    #[test]
    fn rename_parses_a_position_or_a_symbol_and_validates_the_new_name() {
        let cli = TestCli::try_parse_from([
            "hapx",
            "code",
            "rename",
            "entry/Index.ets",
            "--at",
            "2:15",
            "--new-name",
            "total",
        ])
        .unwrap();
        let TestCommand::Code(args) = cli.command;
        let CodeCommand::Rename(args) = args.command else {
            panic!("expected rename");
        };
        let (request, _) = args.into_request().unwrap();
        assert_eq!(request.kind, QueryKind::Rename);
        assert_eq!(request.new_name.as_deref(), Some("total"));

        let cli = TestCli::try_parse_from([
            "hapx",
            "code",
            "rename",
            "--symbol",
            "User.name",
            "--experimental",
            "--new-name",
            "total",
        ])
        .unwrap();
        let TestCommand::Code(args) = cli.command;
        let CodeCommand::Rename(args) = args.command else {
            panic!("expected rename");
        };
        let (request, _) = args.into_request().unwrap();
        assert!(matches!(request.target, QueryTarget::Name(_)));

        let cli = TestCli::try_parse_from([
            "hapx",
            "code",
            "rename",
            "entry/Index.ets",
            "--at",
            "2:15",
            "--new-name",
            "1bad",
        ])
        .unwrap();
        let TestCommand::Code(args) = cli.command;
        let CodeCommand::Rename(args) = args.command else {
            panic!("expected rename");
        };
        assert!(args.into_request().is_err());
        assert!(
            TestCli::try_parse_from(["hapx", "code", "rename", "entry/Index.ets", "--at", "2:15"])
                .is_err(),
            "--new-name is required"
        );
    }

    #[test]
    fn json_and_jq_are_mutually_exclusive() {
        assert!(
            TestCli::try_parse_from([
                "hapx",
                "code",
                "symbols",
                "entry/Index.ets",
                "--json",
                "--jq",
                ".result"
            ])
            .is_err()
        );
    }
}
