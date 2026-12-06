use std::io::IsTerminal as _;

use anyhow::Result;
use clap::{Args, Subcommand};

use crate::{
    cli::JsonArgs,
    context::Context,
    output,
    output::Status,
    paths::AppPaths,
    storage::{ResetPlan, ResetTarget},
};

#[derive(Args, Debug)]
pub struct SelfArgs {
    #[command(subcommand)]
    pub command: SelfCommand,
}

#[derive(Subcommand, Debug)]
pub enum SelfCommand {
    /// Print all resolved configuration and storage paths
    Paths(JsonArgs),
    /// Print the binary version and the storage formats it reads and writes
    Version(JsonArgs),
    /// Remove all local data managed by hapx, keeping project lock files so
    /// running commands stay mutually exclusive
    Reset(ResetArgs),
}

#[derive(Args, Debug)]
pub struct ResetArgs {
    /// Show what would be removed without changing anything
    #[arg(long, conflicts_with = "yes")]
    pub dry_run: bool,
    /// Skip the interactive confirmation
    #[arg(long, short = 'y')]
    pub yes: bool,
    /// Preserve the user-global configuration and its schema
    #[arg(long)]
    pub keep_config: bool,
}

pub fn handle(args: SelfArgs, context: &Context) -> Result<()> {
    match args.command {
        SelfCommand::Paths(args) => {
            let structured =
                output::JsonOutput::new(PATH_FIELDS, args.json, args.jq, "self paths")?;
            let paths = AppPaths::discover()?;
            let rows = path_rows(&paths);
            let value = serde_json::Value::Array(output::record_values(&PATH_HEADERS, &rows));
            match structured {
                Some(output) => {
                    output::result(output.format(&value)?);
                }
                None => output::result(format_paths(&rows)),
            }
            Ok(())
        }
        SelfCommand::Version(args) => {
            let structured =
                output::JsonOutput::new(VERSION_FIELDS, args.json, args.jq, "self version")?;
            let identity = VersionIdentity::current();
            match structured {
                Some(output) => output::result(output.format(&identity.value())?),
                None => output::result(identity.render()),
            }
            Ok(())
        }
        SelfCommand::Reset(args) => reset(args, context),
    }
}

/// The version identity of this binary and of the on-disk formats it owns.
///
/// Every value is read from the module that owns it — the package version from
/// Cargo, the user-configuration schema from the toolchain selection owner, and
/// the cache schema/semantics/build identity from `arkts-lsp`. Nothing here
/// restates a format number, so `hapx self version` cannot drift from the code
/// that writes those formats.
#[derive(Clone, Debug, PartialEq, Eq)]
struct VersionIdentity {
    version: &'static str,
    arkts_lsp_build: String,
    config_schema: i64,
    cache_schema: u32,
    cache_semantics: u32,
}

impl VersionIdentity {
    fn current() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION"),
            arkts_lsp_build: arkts_lsp::index::identity::build_identity(),
            config_schema: crate::commands::toolchain::HOME_CONFIG_SCHEMA_VERSION,
            cache_schema: arkts_lsp::index::identity::INDEX_SCHEMA_VERSION,
            cache_semantics: arkts_lsp::index::identity::INDEX_SEMANTICS_VERSION,
        }
    }

    fn value(&self) -> serde_json::Value {
        serde_json::json!({
            "version": self.version,
            "arktsLspBuildIdentity": self.arkts_lsp_build,
            "configSchema": self.config_schema,
            "cacheSchema": self.cache_schema,
            "cacheSemantics": self.cache_semantics,
        })
    }

    fn render(&self) -> String {
        format!(
            "version {}\narkts-lsp build identity {}\nconfig schema {}\ncache schema {}\ncache semantics {}\n",
            self.version,
            self.arkts_lsp_build,
            self.config_schema,
            self.cache_schema,
            self.cache_semantics
        )
    }
}

const VERSION_FIELDS: &[output::Field] = &[
    output::field("version", "string", "hapx binary version"),
    output::field(
        "arktsLspBuildIdentity",
        "string",
        "Cache build identity recorded by the analysis index",
    ),
    output::field(
        "configSchema",
        "integer",
        "User configuration schema version the binary reads and writes",
    ),
    output::field(
        "cacheSchema",
        "integer",
        "On-disk analysis cache schema version",
    ),
    output::field(
        "cacheSemantics",
        "integer",
        "Analysis cache semantics version",
    ),
];

const PATH_HEADERS: [&str; 3] = ["KIND", "PATH", "OVERRIDE"];
const RESET_HEADERS: [&str; 2] = ["KIND", "PATH"];

const PATH_FIELDS: &[output::Field] = &[
    output::field("kind", "string", "Path class"),
    output::field("path", "string", "Resolved file or directory"),
    output::field("override", "string", "Environment override or HAPX_HOME"),
];

fn path_rows(paths: &AppPaths) -> Vec<Vec<String>> {
    [
        ("config file", paths.config_file(), "HAPX_CONFIG_DIR"),
        ("config", paths.config.clone(), "HAPX_CONFIG_DIR"),
        ("data", paths.data.clone(), "HAPX_DATA_DIR"),
        ("cache", paths.cache.clone(), "HAPX_CACHE_DIR"),
        ("state", paths.state.clone(), "HAPX_STATE_DIR"),
        ("runtime", paths.runtime.clone(), "HAPX_RUNTIME_DIR"),
    ]
    .into_iter()
    .map(|(kind, path, override_name)| {
        vec![
            kind.to_owned(),
            path.display().to_string(),
            format!("{override_name} or HAPX_HOME"),
        ]
    })
    .collect()
}

fn format_paths(rows: &[Vec<String>]) -> String {
    let rows = rows
        .iter()
        .map(|row| {
            let kind = if row[0] == "config file" {
                "config-file".to_owned()
            } else {
                format!("{}-dir", row[0])
            };
            vec![kind, row[1].clone()]
        })
        .collect::<Vec<_>>();
    format!("{}\n", output::table(&["KIND", "PATH"], &rows))
}

fn reset_rows(targets: &[ResetTarget]) -> Vec<Vec<String>> {
    targets
        .iter()
        .map(|target| vec![target.kind.to_owned(), target.path.display().to_string()])
        .collect()
}

fn reset(args: ResetArgs, context: &Context) -> Result<()> {
    let plan = ResetPlan::new(&AppPaths::discover()?, args.keep_config);
    // Refuse early in non-interactive mode without --yes, before printing the
    // table. An agent piping stdin must pass --yes; printing the plan to stdout
    // and then failing would violate the stdout/stderr contract.
    if !args.dry_run && !args.yes && !std::io::stdin().is_terminal() {
        anyhow::bail!("refusing to reset without an interactive terminal; pass --yes to confirm");
    }
    output::result(output::records(&RESET_HEADERS, &reset_rows(&plan.targets)));
    if args.dry_run {
        output::status(context, Status::Finished, "dry run; no files removed");
        return Ok(());
    }
    if !args.yes && !confirm_reset()? {
        output::status(context, Status::Finished, "reset cancelled");
        return Ok(());
    }
    let removed = plan.execute()?;
    output::status(
        context,
        Status::Removed,
        format_args!("{removed} managed path(s)"),
    );
    Ok(())
}

fn confirm_reset() -> Result<bool> {
    output::confirm(
        "Remove the listed hapx-managed data? [y/N] ",
        "refusing to reset without an interactive terminal; pass --yes to confirm",
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::Parser;

    use super::*;
    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        args: SelfArgs,
    }

    #[test]
    fn paths_accepts_default_and_structured_formats() {
        let default = TestCli::try_parse_from(["test", "paths"]).unwrap();
        assert!(matches!(
            default.args.command,
            SelfCommand::Paths(JsonArgs {
                json: false,
                jq: None
            })
        ));

        let json = TestCli::try_parse_from(["test", "paths", "--json"]).unwrap();
        assert!(matches!(
            json.args.command,
            SelfCommand::Paths(JsonArgs {
                json: true,
                jq: None
            })
        ));

        assert!(TestCli::try_parse_from(["test", "paths", "--json", "kind,path"]).is_err());
    }

    #[test]
    fn reset_accepts_safety_and_scope_options() {
        let cli = TestCli::try_parse_from(["test", "reset", "--yes", "--keep-config"]).unwrap();
        assert!(matches!(
            cli.args.command,
            SelfCommand::Reset(ResetArgs {
                dry_run: false,
                yes: true,
                keep_config: true
            })
        ));
        assert!(TestCli::try_parse_from(["test", "reset", "--dry-run", "--yes"]).is_err());
    }

    #[test]
    fn paths_reports_the_config_file_and_every_storage_class() {
        let root = PathBuf::from("/var/lib/hapx");
        let paths = AppPaths {
            home: Some(root.clone()),
            config: root.join("config"),
            data: root.join("data"),
            cache: root.join("cache"),
            state: root.join("state"),
            runtime: root.join("runtime"),
        };

        let rows = path_rows(&paths);
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0][0], "config file");
        assert_eq!(
            rows[0][1],
            root.join("config")
                .join("config.toml")
                .display()
                .to_string()
        );
        assert_eq!(rows[2][2], "HAPX_DATA_DIR or HAPX_HOME");

        let value = serde_json::Value::Array(output::record_values(&PATH_HEADERS, &rows));
        let structured = output::JsonOutput::new(PATH_FIELDS, true, None, "self paths")
            .unwrap()
            .expect("--json requests structured output");
        let json = structured.format(&value).unwrap();
        assert!(json.contains(r#""kind": "config file""#));
        let data = serde_json::to_string(&paths.data.to_string_lossy()).unwrap();
        assert!(json.contains(&format!(r#""path": {data}"#)));
        assert!(json.contains(r#""override": "HAPX_RUNTIME_DIR or HAPX_HOME""#));
    }

    #[test]
    fn version_accepts_default_and_structured_formats() {
        let default = TestCli::try_parse_from(["test", "version"]).unwrap();
        assert!(matches!(
            default.args.command,
            SelfCommand::Version(JsonArgs {
                json: false,
                jq: None
            })
        ));

        let json = TestCli::try_parse_from(["test", "version", "--json"]).unwrap();
        assert!(matches!(
            json.args.command,
            SelfCommand::Version(JsonArgs {
                json: true,
                jq: None
            })
        ));

        assert!(TestCli::try_parse_from(["test", "version", "--json", "--jq", "version"]).is_err());
        assert!(TestCli::try_parse_from(["test", "version", "--jq", "  "]).is_err());
    }

    #[test]
    fn the_identity_reads_each_format_from_its_owner() {
        let identity = VersionIdentity::current();

        assert_eq!(identity.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(
            identity.arkts_lsp_build,
            arkts_lsp::index::identity::build_identity()
        );
        assert_eq!(
            identity.config_schema,
            crate::commands::toolchain::HOME_CONFIG_SCHEMA_VERSION
        );
        assert_eq!(
            identity.cache_schema,
            arkts_lsp::index::identity::INDEX_SCHEMA_VERSION
        );
        assert_eq!(
            identity.cache_semantics,
            arkts_lsp::index::identity::INDEX_SEMANTICS_VERSION
        );

        let value = identity.value();
        assert_eq!(value["version"], identity.version);
        assert_eq!(value["configSchema"], identity.config_schema);
        assert_eq!(value["cacheSchema"], identity.cache_schema);
        assert_eq!(value["cacheSemantics"], identity.cache_semantics);

        let rendered = identity.render();
        for expected in [
            format!("version {}\n", identity.version),
            format!("arkts-lsp build identity {}\n", identity.arkts_lsp_build),
            format!("config schema {}\n", identity.config_schema),
            format!("cache schema {}\n", identity.cache_schema),
            format!("cache semantics {}\n", identity.cache_semantics),
        ] {
            assert!(rendered.contains(&expected), "{rendered}");
        }
    }
}
