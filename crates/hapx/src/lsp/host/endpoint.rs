// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The `lsp-host` endpoint contract: transports, defaults, parsing and the
//! user-global configuration precedence.
//!
//! An endpoint is a value, not a process: every rule here is a pure function so
//! the command line, the user configuration and the built-in default resolve to
//! exactly one listener before a socket, lock or file exists. The transport
//! layer below this module only binds the resolved endpoint.
//!
//! # Endpoint spelling
//!
//! The canonical spellings are the ones the discovery record stores and a
//! client passes back:
//!
//! | Transport | Canonical endpoint |
//! | --- | --- |
//! | Unix IPC | `unix:/absolute/path/to/lsp-host.sock` |
//! | Windows IPC | `pipe:\\.\pipe\hapx-lsp-host-<user>` |
//! | Loopback TCP | `tcp:127.0.0.1:9257` |
//!
//! `--endpoint` also accepts a bare absolute socket path, a bare
//! `\\.\pipe\...` name and a bare `host:port`; the shape selects the
//! transport. These are endpoint strings, not RFC 3986 URIs: the part after
//! `unix:` is the verbatim filesystem path (spaces included), and there is no
//! percent-encoding layer.
//!
//! # Precedence and conflicts
//!
//! For each setting the command line wins over the user configuration, which
//! wins over the built-in default. A transport spelled by an endpoint scheme is
//! **specific to that endpoint**, so an explicitly supplied transport that
//! disagrees with it is a usage error rather than a silently ignored value. A
//! bare endpoint takes its transport from its own shape (absolute path → IPC,
//! `host:port` → TCP), which is why `--transport` only decides the *default*
//! endpoint and validates explicit ones.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result, bail};

/// The Unix domain socket file name inside the hapx runtime directory.
pub const IPC_SOCKET_FILE: &str = "lsp-host.sock";
/// The discovery record file name inside the hapx runtime directory.
pub const DISCOVERY_FILE: &str = "lsp-host.json";
/// The startup lock file name inside the hapx runtime directory.
pub const LOCK_FILE: &str = "lsp-host.lock";
/// The discovery record schema this build reads and writes.
pub const DISCOVERY_SCHEMA: u32 = 1;
/// The project-convention TCP port. It is not an IANA-assigned service port.
pub const DEFAULT_TCP_PORT: u16 = 9257;
/// How long a graceful shutdown waits for connected clients to leave.
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// The IPC socket path limit of `sockaddr_un::sun_path`, excluding the NUL.
///
/// macOS uses 104 bytes and Linux 108; the smaller non-Linux value keeps one
/// conservative rule for every Unix target. A path at the limit is accepted;
/// one byte more is refused. The limit already excludes the terminating NUL,
/// so the transport's `sun_path` still has room for it.
#[cfg(target_os = "linux")]
const UNIX_SOCKET_PATH_MAX: usize = 107;
#[cfg(not(target_os = "linux"))]
const UNIX_SOCKET_PATH_MAX: usize = 103;

/// The two transports the host can listen on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Transport {
    /// The current user's IPC endpoint (Unix socket or Windows named pipe)
    Ipc,
    /// A loopback TCP endpoint
    Tcp,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ipc => "ipc",
            Self::Tcp => "tcp",
        }
    }

    /// Parse the configuration spelling. Unknown values are errors, never a
    /// silent fallback to IPC.
    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "ipc" => Ok(Self::Ipc),
            "tcp" => Ok(Self::Tcp),
            other => bail!("unknown lsp-host transport {other:?}; expected `ipc` or `tcp`"),
        }
    }
}

/// The host operating system's IPC naming rule.
///
/// Kept explicit rather than inferred at every call site so the naming rules
/// are testable on any host: `HostOs::current()` is the only platform branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostOs {
    Unix,
    Windows,
}

impl HostOs {
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }
}

/// A resolved listener endpoint. The variant is the wire/naming rule, not a
/// platform guess at the point of use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// An absolute Unix domain socket path.
    Unix(PathBuf),
    /// A full Windows named-pipe name (`\\.\pipe\...`).
    Pipe(String),
    /// A loopback TCP address.
    Tcp(SocketAddr),
}

impl Endpoint {
    pub fn transport(&self) -> Transport {
        match self {
            Self::Unix(_) | Self::Pipe(_) => Transport::Ipc,
            Self::Tcp(_) => Transport::Tcp,
        }
    }

    /// The canonical spelling stored in the discovery record.
    ///
    /// Unix paths must be UTF-8: the discovery record is JSON and a client that
    /// reads it must be able to reconstruct the same endpoint. Refusing here is
    /// better than writing a lossy path no client can connect to.
    pub fn canonical(&self) -> Result<String> {
        match self {
            Self::Unix(path) => {
                let path = path.to_str().with_context(|| {
                    format!(
                        "IPC endpoint {} is not valid UTF-8; choose a UTF-8 runtime directory",
                        path.display()
                    )
                })?;
                Ok(format!("unix:{path}"))
            }
            Self::Pipe(name) => Ok(format!("pipe:{name}")),
            Self::Tcp(address) => Ok(format!("tcp:{address}")),
        }
    }

    /// A display spelling for diagnostics. Unlike [`Self::canonical`] this never
    /// fails; it is only for messages and logs.
    pub fn display(&self) -> String {
        match self {
            Self::Unix(path) => format!("unix:{}", path.display()),
            Self::Pipe(name) => format!("pipe:{name}"),
            Self::Tcp(address) => format!("tcp:{address}"),
        }
    }

    /// Validate everything a listener needs before any side effect runs.
    ///
    /// [`Self::ensure_supported`] covers the platform; this also re-checks the
    /// loopback and path/pipe limits for callers that construct an endpoint
    /// directly instead of going through [`parse_endpoint`] or [`resolve`].
    pub fn validate(&self, os: HostOs) -> Result<()> {
        self.ensure_supported(os)?;
        match self {
            Self::Unix(path) => validate_unix_socket_path(path)?,
            Self::Pipe(name) => validate_pipe_name(name)?,
            Self::Tcp(address) => {
                if !address.ip().is_loopback() {
                    bail!(
                        "refusing non-loopback TCP address {address}; the shared host serves this machine only and has no authentication for remote clients"
                    );
                }
            }
        }
        self.canonical()?;
        Ok(())
    }

    /// Refuse an endpoint whose variant the current platform cannot bind.
    pub fn ensure_supported(&self, os: HostOs) -> Result<()> {
        match (self, os) {
            (Self::Unix(_), HostOs::Unix)
            | (Self::Pipe(_), HostOs::Windows)
            | (Self::Tcp(_), _) => Ok(()),
            (Self::Unix(_), HostOs::Windows) => bail!(
                "Unix socket endpoints are not available on Windows; use a `pipe:` endpoint or --transport tcp"
            ),
            (Self::Pipe(_), HostOs::Unix) => bail!(
                "named-pipe endpoints are only available on Windows; use a `unix:` endpoint or --transport tcp"
            ),
        }
    }
}

/// The built-in default IPC endpoint for the current user.
///
/// Unix uses `<runtime>/lsp-host.sock`; Windows uses a named pipe containing the
/// current user identity. The runtime directory is passed in explicitly (rather
/// than read from the environment) so a test can redirect it without touching
/// the developer's directories.
pub fn default_ipc_endpoint(runtime: &Path, os: HostOs, user: &str) -> Result<Endpoint> {
    match os {
        HostOs::Unix => {
            validate_runtime(runtime)?;
            let path = runtime.join(IPC_SOCKET_FILE);
            validate_unix_socket_path(&path)?;
            Ok(Endpoint::Unix(path))
        }
        HostOs::Windows => Ok(Endpoint::Pipe(pipe_name_for_user(user)?)),
    }
}

/// The built-in default TCP endpoint.
pub fn default_tcp_endpoint() -> Endpoint {
    Endpoint::Tcp(SocketAddr::from(([127, 0, 0, 1], DEFAULT_TCP_PORT)))
}

/// Resolve the endpoint from its text spelling.
///
/// A scheme selects the transport; a bare value selects it by shape. Relative
/// IPC paths, non-loopback TCP addresses, unsupported schemes and URI-style
/// `://` spellings are refused here, before a listener exists.
pub fn parse_endpoint(text: &str) -> Result<Endpoint> {
    let text = text.trim();
    if text.is_empty() {
        bail!("--endpoint must not be empty");
    }
    if text.contains("://") {
        bail!(
            "endpoint {text:?} is not supported; write `unix:<absolute path>`, `pipe:<name>` or `tcp:<loopback-ip>:<port>` (no `://`)"
        );
    }
    if let Some((scheme, rest)) = split_scheme(text) {
        return match scheme {
            "unix" => parse_unix(rest),
            "pipe" => parse_pipe(rest),
            "tcp" => parse_tcp(rest),
            other => bail!(
                "endpoint scheme {other:?} is not supported; expected `unix:`, `pipe:` or `tcp:`"
            ),
        };
    }
    if text.starts_with('/') {
        return parse_unix(text);
    }
    if text.starts_with(r"\\.\pipe\") {
        return parse_pipe(text);
    }
    if text.contains('/') || text.contains('\\') {
        bail!(
            "IPC endpoint {text:?} must be an absolute Unix socket path or a full `\\\\.\\pipe\\...` name"
        );
    }
    // A colon means the value was meant as an address; return the TCP parser's
    // own error so a non-loopback host is reported as such instead of as a
    // shape mismatch.
    if text.contains(':') {
        return parse_tcp(text);
    }
    bail!("endpoint {text:?} is neither an absolute IPC path/pipe name nor `<loopback-ip>:<port>`")
}

/// Split a spelling into an ASCII-alphabetic scheme and its remainder.
///
/// `127.0.0.1:9257` and `/tmp/a:b` contain a colon but are not schemes, so the
/// scheme must be all ASCII letters; everything else is left to shape parsing.
fn split_scheme(text: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = text.split_once(':')?;
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic() && byte.is_ascii_lowercase())
    {
        return None;
    }
    Some((scheme, rest))
}

fn parse_unix(text: &str) -> Result<Endpoint> {
    if text.is_empty() {
        bail!("`unix:` endpoint has an empty path");
    }
    let path = PathBuf::from(text);
    if !path.is_absolute() {
        bail!(
            "IPC endpoint {text:?} must be an absolute path; relative paths would depend on the working directory"
        );
    }
    validate_unix_socket_path(&path)?;
    Ok(Endpoint::Unix(path))
}

fn parse_pipe(text: &str) -> Result<Endpoint> {
    let text = text.trim_end();
    let name = if text.is_empty() {
        bail!("`pipe:` endpoint has an empty name");
    } else if let Some(name) = text.strip_prefix(r"\\.\pipe\") {
        if name.is_empty() {
            bail!("`pipe:` endpoint has an empty pipe name");
        }
        format!(r"\\.\pipe\{name}")
    } else if text.contains('\\') || text.contains('/') {
        bail!(
            "named-pipe endpoint {text:?} must be `pipe:\\\\.\\pipe\\<name>`; use the full pipe path"
        );
    } else {
        format!(r"\\.\pipe\{text}")
    };
    validate_pipe_name(&name)?;
    Ok(Endpoint::Pipe(name))
}

fn validate_pipe_name(name: &str) -> Result<()> {
    if name.len() > 256 {
        bail!("named-pipe endpoint {name:?} is longer than the Windows 256-character limit");
    }
    if !name.starts_with(r"\\.\pipe\") {
        bail!("named-pipe endpoint {name:?} must use the full `\\\\.\\pipe\\...` form");
    }
    Ok(())
}

fn parse_tcp(text: &str) -> Result<Endpoint> {
    let address: SocketAddr = text.parse().with_context(|| {
        format!("TCP endpoint {text:?} must be `<loopback-ip>:<port>`, for example 127.0.0.1:9257")
    })?;
    if !address.ip().is_loopback() {
        bail!(
            "refusing non-loopback TCP address {address}; the shared host serves this machine only and has no authentication for remote clients"
        );
    }
    Ok(Endpoint::Tcp(address))
}

fn validate_runtime(runtime: &Path) -> Result<()> {
    if runtime.as_os_str().is_empty() {
        bail!("the hapx runtime directory is empty; set HAPX_RUNTIME_DIR to an absolute path");
    }
    if !runtime.is_absolute() {
        bail!(
            "the hapx runtime directory {} must be absolute; a relative runtime would depend on the working directory",
            runtime.display()
        );
    }
    Ok(())
}

fn validate_unix_socket_path(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        bail!(
            "Unix socket path {} must be absolute; a relative path would depend on the working directory",
            path.display()
        );
    }
    let text = path.to_str().with_context(|| {
        format!(
            "Unix socket path {} is not valid UTF-8; set HAPX_RUNTIME_DIR to a UTF-8 path",
            path.display()
        )
    })?;
    if text.contains('\0') {
        bail!("Unix socket path contains a NUL byte");
    }
    let length = text.len();
    if length > UNIX_SOCKET_PATH_MAX {
        bail!(
            "Unix socket path is {length} bytes, above the platform limit of {UNIX_SOCKET_PATH_MAX} bytes: {text}; set HAPX_RUNTIME_DIR to a shorter directory"
        );
    }
    Ok(())
}

/// The named pipe containing the current user identity.
///
/// Only ASCII letters, digits, `-`, `_` and `.` survive; every other character
/// becomes `_`, and the result is capped so the full pipe name stays within the
/// Windows limit. An empty identity is refused rather than falling back to a
/// pipe every user would share.
pub fn pipe_name_for_user(user: &str) -> Result<String> {
    let mut sanitized = String::with_capacity(user.len());
    for character in user.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
            sanitized.push(character);
        } else {
            sanitized.push('_');
        }
        if sanitized.len() >= 64 {
            break;
        }
    }
    if sanitized.is_empty() {
        bail!("could not determine the current Windows user name for the lsp-host named pipe");
    }
    Ok(format!(r"\\.\pipe\hapx-lsp-host-{sanitized}"))
}

/// The user-global configuration values this feature reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileConfig {
    pub transport: Option<Transport>,
    pub endpoint: Option<String>,
    /// Initialized-connection budget (`[lsp_host] max_connections`).
    pub max_connections: Option<usize>,
    /// Project loads in flight (`[lsp_host] max_concurrent_loads`).
    pub max_concurrent_loads: Option<usize>,
    /// Automatic project contexts across connections
    /// (`[lsp_host] max_auto_projects`).
    pub max_auto_projects: Option<usize>,
    /// Shared-input cache ceiling in bytes (`[lsp_host] max_cache_bytes`).
    pub max_cache_bytes: Option<usize>,
    /// The shared host process's accounted-cache envelope
    /// (`[lsp_host] max_memory_bytes`).
    pub max_memory_bytes: Option<usize>,
}

impl FileConfig {
    /// The host-wide resource envelope this configuration selects, validated.
    ///
    /// Unset keys take the built-in defaults, so an existing `config.toml` with
    /// only `transport`/`endpoint` keeps the pre- behaviour.
    pub fn host_budget(&self) -> Result<crate::lsp::host::HostBudget, String> {
        let defaults = crate::lsp::host::HostBudget::default();
        let memory_bytes = self
            .max_memory_bytes
            .unwrap_or(arkts_lsp::DEFAULT_LSP_MEMORY_BYTES);
        let memory = arkts_lsp::LspMemoryBudget::balanced(memory_bytes);
        let cache_bytes = self.max_cache_bytes.unwrap_or(memory.shared_inputs_bytes());
        let budget = crate::lsp::host::HostBudget {
            max_connections: self.max_connections.unwrap_or(defaults.max_connections),
            max_concurrent_loads: self
                .max_concurrent_loads
                .unwrap_or(defaults.max_concurrent_loads),
            max_auto_projects: self.max_auto_projects.unwrap_or(defaults.max_auto_projects),
            cache_bytes,
            accounted_cache_bytes: memory_bytes,
            bases: defaults.bases,
        };
        budget.validate()?;
        Ok(budget)
    }
}

/// Parse the `[lsp_host]` table.
///
/// Unknown keys are errors: the published schema declares
/// `additionalProperties: false`, so silently ignoring a typo would make the
/// user believe a setting took effect when it did not.
pub fn parse_file_config(value: &toml::Value, path: &Path) -> Result<FileConfig> {
    let Some(table) = value.get("lsp_host") else {
        return Ok(FileConfig::default());
    };
    let table = table.as_table().with_context(|| {
        format!(
            "field 'lsp_host' in {} must be a table, found {}",
            path.display(),
            table.type_str()
        )
    })?;
    for key in table.keys() {
        if !matches!(
            key.as_str(),
            "transport"
                | "endpoint"
                | "max_connections"
                | "max_concurrent_loads"
                | "max_auto_projects"
                | "max_cache_bytes"
                | "max_memory_bytes"
        ) {
            bail!(
                "unknown key 'lsp_host.{key}' in {}; expected `transport`, `endpoint`, \
                 `max_connections`, `max_concurrent_loads`, `max_auto_projects` or \
                 `max_cache_bytes`, `max_memory_bytes`",
                path.display()
            );
        }
    }
    let transport = match table.get("transport") {
        None => None,
        Some(toml::Value::String(text)) => Some(
            Transport::parse(text)
                .with_context(|| format!("field 'lsp_host.transport' in {}", path.display()))?,
        ),
        Some(other) => bail!(
            "field 'lsp_host.transport' in {} must be a string, found {}",
            path.display(),
            other.type_str()
        ),
    };
    let endpoint = match table.get("endpoint") {
        None => None,
        Some(toml::Value::String(text)) => {
            if text.trim().is_empty() {
                bail!(
                    "field 'lsp_host.endpoint' in {} must not be empty; remove it to use the default",
                    path.display()
                );
            }
            Some(text.clone())
        }
        Some(other) => bail!(
            "field 'lsp_host.endpoint' in {} must be a string, found {}",
            path.display(),
            other.type_str()
        ),
    };
    Ok(FileConfig {
        transport,
        endpoint,
        max_connections: budget_integer(table, "max_connections", path)?,
        max_concurrent_loads: budget_integer(table, "max_concurrent_loads", path)?,
        max_auto_projects: budget_integer(table, "max_auto_projects", path)?,
        max_cache_bytes: budget_integer(table, "max_cache_bytes", path)?,
        max_memory_bytes: memory_budget_integer(table, "max_memory_bytes", path)?,
    })
}

fn memory_budget_integer(table: &toml::Table, key: &str, path: &Path) -> Result<Option<usize>> {
    let Some(bytes) = budget_integer(table, key, path)? else {
        return Ok(None);
    };
    if bytes < arkts_lsp::MIN_LSP_MEMORY_BYTES {
        bail!(
            "field 'lsp_host.{key}' in {} must be at least {} bytes",
            path.display(),
            arkts_lsp::MIN_LSP_MEMORY_BYTES
        );
    }
    Ok(Some(bytes))
}

/// Parse one positive integer budget key.
///
/// A budget of zero cannot serve the documented contract (no connection, no
/// load, no project, no cache), so it is refused here with the key and the
/// config file rather than accepted and discovered at runtime.
fn budget_integer(table: &toml::Table, key: &str, path: &Path) -> Result<Option<usize>> {
    let Some(value) = table.get(key) else {
        return Ok(None);
    };
    let integer = value.as_integer().with_context(|| {
        format!(
            "field 'lsp_host.{key}' in {} must be a positive integer, found {}",
            path.display(),
            value.type_str()
        )
    })?;
    let count = usize::try_from(integer).map_err(|_| {
        anyhow::anyhow!(
            "field 'lsp_host.{key}' in {} must be a positive integer, found {integer}",
            path.display()
        )
    })?;
    if count == 0 {
        bail!(
            "field 'lsp_host.{key}' in {} must be at least 1; remove it to use the default",
            path.display()
        );
    }
    Ok(Some(count))
}

/// Read `[lsp_host]` from the user configuration, if the file exists.
pub fn load_file_config(paths: &crate::paths::AppPaths) -> Result<FileConfig> {
    let path = paths.config_file();
    let Some(value) = crate::toolchain::read_config(&path)? else {
        return Ok(FileConfig::default());
    };
    crate::toolchain::validate_home_config_schema(&path, &value)?;
    parse_file_config(&value, &path)
}

/// Where one effective setting came from, for the startup summary and tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingSource {
    CommandLine,
    UserConfig,
    Builtin,
}

impl SettingSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CommandLine => "command line",
            Self::UserConfig => "user configuration",
            Self::Builtin => "built-in default",
        }
    }
}

/// The command-line values this module resolves.
#[derive(Clone, Copy, Debug, Default)]
pub struct ResolveRequest<'a> {
    pub transport: Option<Transport>,
    pub endpoint: Option<&'a str>,
}

/// One endpoint after precedence, conflict checks and platform validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedHost {
    pub endpoint: Endpoint,
    pub transport: Transport,
    pub transport_source: SettingSource,
    pub endpoint_source: SettingSource,
}

/// Resolve the endpoint the host must bind.
pub fn resolve(
    request: ResolveRequest<'_>,
    config: &FileConfig,
    runtime: &Path,
    os: HostOs,
    user: &str,
) -> Result<ResolvedHost> {
    let cli_endpoint = match request.endpoint {
        Some(text) => Some(parse_endpoint(text).context("--endpoint is invalid")?),
        None => None,
    };
    // A lower-precedence endpoint is parsed only when no command-line endpoint
    // supplies the value: an invalid configuration must not block an explicit,
    // valid `--endpoint`.
    let config_endpoint = match (request.endpoint, config.endpoint.as_deref()) {
        (Some(_), _) | (None, None) => None,
        (None, Some(text)) => Some(
            parse_endpoint(text)
                .with_context(|| "user configuration field 'lsp_host.endpoint' is invalid")?,
        ),
    };

    // An endpoint's scheme is the most specific transport statement; an
    // explicitly supplied transport that disagrees is a mistake, not an
    // override, because silently ignoring either value would hide the intent.
    if let (Some(transport), Some(endpoint)) = (request.transport, cli_endpoint.as_ref())
        && transport != endpoint.transport()
    {
        bail!(
            "--transport {} disagrees with --endpoint {}; make both name the same transport or drop one",
            transport.as_str(),
            endpoint.canonical()?
        );
    }
    if let (Some(transport), Some(endpoint)) = (request.transport, config_endpoint.as_ref())
        && cli_endpoint.is_none()
        && transport != endpoint.transport()
    {
        bail!(
            "--transport {} disagrees with lsp_host.endpoint {} from the user configuration; pass --endpoint or fix the configuration",
            transport.as_str(),
            endpoint.canonical()?
        );
    }
    if let (Some(transport), Some(endpoint)) = (config.transport, config_endpoint.as_ref())
        && transport != endpoint.transport()
    {
        bail!(
            "user configuration lsp_host.transport {} disagrees with lsp_host.endpoint {}; make both name the same transport",
            transport.as_str(),
            endpoint.canonical()?
        );
    }

    let (endpoint, endpoint_source) = if let Some(endpoint) = cli_endpoint {
        (endpoint, SettingSource::CommandLine)
    } else if let Some(endpoint) = config_endpoint {
        (endpoint, SettingSource::UserConfig)
    } else {
        let transport = request
            .transport
            .or(config.transport)
            .unwrap_or(Transport::Ipc);
        let endpoint = match transport {
            Transport::Ipc => default_ipc_endpoint(runtime, os, user)?,
            Transport::Tcp => default_tcp_endpoint(),
        };
        (endpoint, SettingSource::Builtin)
    };

    let transport = endpoint.transport();
    let transport_source = if request.transport == Some(transport) {
        SettingSource::CommandLine
    } else if endpoint_source == SettingSource::CommandLine
        || endpoint_source == SettingSource::UserConfig
    {
        endpoint_source
    } else if config.transport == Some(transport) {
        SettingSource::UserConfig
    } else {
        SettingSource::Builtin
    };

    // The discovery record stores the canonical spelling, so an endpoint that
    // cannot be rendered, documented or bound is refused before a listener or
    // runtime directory exists.
    endpoint.validate(os)?;
    Ok(ResolvedHost {
        endpoint,
        transport,
        transport_source,
        endpoint_source,
    })
}

/// Parse a duration option value such as `500ms`, `5s` or `2m`.
///
/// This is the one span parser the CLI uses; the native backend's
/// [`crate::lsp::native::parse_duration`] owns the rules, and this wrapper only
/// adapts the error to clap's value-parser contract.
pub fn parse_span(value: &str) -> Result<Duration, String> {
    crate::lsp::native::parse_duration(value).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    use super::*;

    #[cfg(unix)]
    const RUNTIME: &str = "/home/user/.cache/hapx/runtime";
    #[cfg(windows)]
    const RUNTIME: &str = r"C:\Users\user\AppData\Local\hapx\runtime";
    #[cfg(unix)]
    const UNIX_ENDPOINT: &str = "unix:/tmp/hapx/lsp-host.sock";
    #[cfg(windows)]
    const UNIX_ENDPOINT: &str = r"unix:C:\tmp\hapx\lsp-host.sock";
    #[cfg(unix)]
    const SELECTED_ENDPOINT: &str = "unix:/tmp/selected.sock";
    #[cfg(windows)]
    const SELECTED_ENDPOINT: &str = r"unix:C:\tmp\selected.sock";

    fn runtime() -> PathBuf {
        PathBuf::from(RUNTIME)
    }

    #[test]
    fn the_default_ipc_endpoint_is_the_runtime_socket_and_does_not_use_cwd() {
        let endpoint = default_ipc_endpoint(&runtime(), HostOs::Unix, "proxy-user").unwrap();
        assert_eq!(endpoint, Endpoint::Unix(runtime().join(IPC_SOCKET_FILE)));
        assert_eq!(
            endpoint.canonical().unwrap(),
            format!("unix:{}", runtime().join(IPC_SOCKET_FILE).display())
        );

        let pipe = default_ipc_endpoint(&runtime(), HostOs::Windows, "proxy-user").unwrap();
        assert_eq!(
            pipe,
            Endpoint::Pipe(r#"\\.\pipe\hapx-lsp-host-proxy-user"#.to_owned())
        );
        assert_eq!(
            pipe.canonical().unwrap(),
            r"pipe:\\.\pipe\hapx-lsp-host-proxy-user"
        );
    }

    #[test]
    fn the_default_tcp_endpoint_is_loopback_9257() {
        assert_eq!(
            default_tcp_endpoint(),
            Endpoint::Tcp(SocketAddr::from(([127, 0, 0, 1], DEFAULT_TCP_PORT)))
        );
    }

    #[test]
    fn a_relative_or_too_long_runtime_is_refused_with_a_way_out() {
        let relative = default_ipc_endpoint(Path::new("runtime"), HostOs::Unix, "proxy-user")
            .expect_err("relative runtime");
        assert!(relative.to_string().contains("absolute"), "{relative}");

        #[cfg(unix)]
        let base = PathBuf::from("/tmp");
        #[cfg(windows)]
        let base = PathBuf::from(r"C:\tmp");
        let long = base.join("a".repeat(UNIX_SOCKET_PATH_MAX));
        let error = default_ipc_endpoint(&long, HostOs::Unix, "proxy-user").expect_err("too long");
        let message = error.to_string();
        assert!(message.contains("platform limit"), "{message}");
        assert!(message.contains("HAPX_RUNTIME_DIR"), "{message}");
    }

    #[test]
    fn the_windows_pipe_name_carries_the_user_and_is_sanitized() {
        assert_eq!(
            pipe_name_for_user("proxy-user smith").unwrap(),
            r"\\.\pipe\hapx-lsp-host-proxy-user_smith"
        );
        assert_eq!(
            pipe_name_for_user("a/b\\c").unwrap(),
            r"\\.\pipe\hapx-lsp-host-a_b_c"
        );
        assert!(pipe_name_for_user("").is_err());
        let long = pipe_name_for_user(&"x".repeat(200)).unwrap();
        assert!(long.len() <= 256, "{long}");
    }

    #[test]
    fn endpoint_spellings_round_trip_through_the_canonical_form() {
        for text in [
            UNIX_ENDPOINT,
            "tcp:127.0.0.1:9257",
            "127.0.0.1:9257",
            "tcp:[::1]:9257",
            r"\\.\pipe\hapx-lsp-host-proxy-user",
            "pipe:hapx-lsp-host-proxy-user",
        ] {
            let endpoint = parse_endpoint(text).unwrap_or_else(|error| panic!("{text}: {error}"));
            let canonical = endpoint.canonical().unwrap();
            assert_eq!(
                parse_endpoint(&canonical).unwrap(),
                endpoint,
                "{text} -> {canonical}"
            );
        }
        assert_eq!(
            parse_endpoint("pipe:hapx").unwrap(),
            Endpoint::Pipe(r"\\.\pipe\hapx".to_owned())
        );
    }

    #[test]
    fn the_endpoint_scheme_wins_over_the_shape_and_bad_uris_are_refused() {
        assert_eq!(
            parse_endpoint("tcp:127.0.0.1:0").unwrap(),
            Endpoint::Tcp(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            "port 0 is an explicit ephemeral loopback request"
        );
        assert_eq!(
            parse_endpoint("tcp:[::1]:9257").unwrap(),
            Endpoint::Tcp(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 9257))
        );
        for text in [
            "http://127.0.0.1:9257",
            "tcp:0.0.0.0:9257",
            "0.0.0.0:9257",
            "tcp:localhost:9257",
            "tcp:127.0.0.1",
            "tcp:127.0.0.1:70000",
            "unix:relative.sock",
            "unix:",
            "pipe:",
            "",
        ] {
            assert!(parse_endpoint(text).is_err(), "{text:?} should be refused");
        }
        let message = parse_endpoint("0.0.0.0:9257")
            .expect_err("non-loopback")
            .to_string();
        assert!(message.contains("non-loopback"), "{message}");
    }

    #[test]
    fn a_bare_relative_path_is_not_mistaken_for_tcp() {
        let error = parse_endpoint("entry.sock").expect_err("relative path");
        let message = error.to_string();
        assert!(message.contains("absolute IPC path"), "{message}");
    }

    #[test]
    fn platform_validation_refuses_the_other_platforms_endpoint() {
        let unix = Endpoint::Unix(PathBuf::from("/tmp/x.sock"));
        assert!(unix.ensure_supported(HostOs::Unix).is_ok());
        assert!(unix.ensure_supported(HostOs::Windows).is_err());

        let pipe = Endpoint::Pipe(r"\\.\pipe\x".to_owned());
        assert!(pipe.ensure_supported(HostOs::Windows).is_ok());
        assert!(pipe.ensure_supported(HostOs::Unix).is_err());

        assert!(
            Endpoint::Tcp(default_tcp_endpoint_address())
                .ensure_supported(HostOs::Unix)
                .is_ok()
        );
    }

    fn default_tcp_endpoint_address() -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], DEFAULT_TCP_PORT))
    }

    fn config(text: &str) -> toml::Value {
        text.parse().expect("test TOML")
    }

    #[test]
    fn the_user_configuration_parses_only_the_documented_keys() {
        let parsed = parse_file_config(
            &config(
                r#"
                [lsp_host]
                transport = "tcp"
                endpoint = "tcp:127.0.0.1:9257"
                "#,
            ),
            Path::new("/home/user/.config/hapx/config.toml"),
        )
        .unwrap();
        assert_eq!(parsed.transport, Some(Transport::Tcp));
        assert_eq!(parsed.endpoint.as_deref(), Some("tcp:127.0.0.1:9257"));

        let unknown = parse_file_config(
            &config(
                r#"
                [lsp_host]
                port = 9257
                "#,
            ),
            Path::new("/tmp/config.toml"),
        )
        .expect_err("unknown key");
        assert!(unknown.to_string().contains("unknown key"), "{unknown}");

        let bad_transport = parse_file_config(
            &config(
                r#"
                [lsp_host]
                transport = "udp"
                "#,
            ),
            Path::new("/tmp/config.toml"),
        )
        .expect_err("bad transport");
        assert!(format!("{bad_transport:#}").contains("unknown lsp-host transport"));
    }

    #[test]
    fn command_line_beats_user_configuration_which_beats_the_builtin_default() {
        let runtime = runtime();
        let empty = FileConfig::default();

        let builtin = resolve(
            ResolveRequest::default(),
            &empty,
            &runtime,
            HostOs::Unix,
            "proxy-user",
        )
        .unwrap();
        assert_eq!(builtin.transport, Transport::Ipc);
        assert_eq!(builtin.endpoint_source, SettingSource::Builtin);
        assert_eq!(
            builtin.endpoint,
            Endpoint::Unix(runtime.join(IPC_SOCKET_FILE))
        );

        let configured = FileConfig {
            transport: Some(Transport::Tcp),
            endpoint: Some("tcp:127.0.0.1:9300".to_owned()),
            ..FileConfig::default()
        };
        let from_config = resolve(
            ResolveRequest::default(),
            &configured,
            &runtime,
            HostOs::Unix,
            "proxy-user",
        )
        .unwrap();
        assert_eq!(from_config.transport, Transport::Tcp);
        assert_eq!(from_config.endpoint_source, SettingSource::UserConfig);
        assert_eq!(
            from_config.endpoint,
            Endpoint::Tcp("127.0.0.1:9300".parse().unwrap())
        );

        let from_cli = resolve(
            ResolveRequest {
                transport: None,
                endpoint: Some("tcp:127.0.0.1:9400"),
            },
            &configured,
            &runtime,
            HostOs::Unix,
            "proxy-user",
        )
        .unwrap();
        assert_eq!(from_cli.endpoint_source, SettingSource::CommandLine);
        assert_eq!(
            from_cli.endpoint,
            Endpoint::Tcp("127.0.0.1:9400".parse().unwrap())
        );

        assert_eq!(
            parse_span("5s").unwrap(),
            Duration::from_secs(5),
            "the shared span parser is wired through"
        );
    }

    #[test]
    fn a_transport_that_disagrees_with_an_endpoint_is_a_usage_error() {
        let runtime = runtime();
        let request = ResolveRequest {
            transport: Some(Transport::Tcp),
            endpoint: Some(UNIX_ENDPOINT),
        };
        let error = resolve(
            request,
            &FileConfig::default(),
            &runtime,
            HostOs::Unix,
            "proxy-user",
        )
        .expect_err("conflict");
        assert!(error.to_string().contains("disagrees"), "{error}");

        let inconsistent = FileConfig {
            transport: Some(Transport::Ipc),
            endpoint: Some("tcp:127.0.0.1:9257".to_owned()),
            ..FileConfig::default()
        };
        let error = resolve(
            ResolveRequest::default(),
            &inconsistent,
            &runtime,
            HostOs::Unix,
            "proxy-user",
        )
        .expect_err("inconsistent config");
        assert!(error.to_string().contains("disagrees"), "{error}");
    }

    #[test]
    fn a_pipe_endpoint_on_unix_is_refused_with_the_alternative() {
        let error = resolve(
            ResolveRequest {
                transport: None,
                endpoint: Some("pipe:hapx"),
            },
            &FileConfig::default(),
            Path::new("/run/user/501/hapx"),
            HostOs::Unix,
            "proxy-user",
        )
        .expect_err("pipe on unix");
        assert!(
            error.to_string().contains("only available on Windows"),
            "{error}"
        );
    }

    #[test]
    fn an_invalid_configuration_endpoint_does_not_block_a_valid_command_line_endpoint() {
        let runtime = runtime();
        let invalid = FileConfig {
            transport: None,
            endpoint: Some("http://not-an-endpoint".to_owned()),
            ..FileConfig::default()
        };
        let resolved = resolve(
            ResolveRequest {
                transport: None,
                endpoint: Some(SELECTED_ENDPOINT),
            },
            &invalid,
            &runtime,
            HostOs::Unix,
            "proxy-user",
        )
        .expect("the higher-precedence endpoint wins without parsing the config value");
        assert_eq!(
            resolved.endpoint,
            Endpoint::Unix(PathBuf::from(SELECTED_ENDPOINT.trim_start_matches("unix:")))
        );
        assert_eq!(resolved.endpoint_source, SettingSource::CommandLine);

        // With no command-line endpoint the malformed configuration is still
        // reported instead of being silently ignored.
        let error = resolve(
            ResolveRequest::default(),
            &invalid,
            Path::new("/run/user/501/hapx"),
            HostOs::Unix,
            "proxy-user",
        )
        .expect_err("the configuration endpoint is the effective value");
        assert!(
            format!("{error:#}").contains("user configuration field 'lsp_host.endpoint'"),
            "{error:#}"
        );
    }

    #[test]
    fn transport_tcp_without_an_endpoint_selects_the_documented_default() {
        let resolved = resolve(
            ResolveRequest {
                transport: Some(Transport::Tcp),
                endpoint: None,
            },
            &FileConfig::default(),
            Path::new("/run/user/501/hapx"),
            HostOs::Unix,
            "proxy-user",
        )
        .unwrap();
        assert_eq!(
            resolved.endpoint,
            Endpoint::Tcp("127.0.0.1:9257".parse().unwrap())
        );
        assert_eq!(resolved.transport, Transport::Tcp);
        assert_eq!(resolved.transport_source, SettingSource::CommandLine);
        assert_eq!(resolved.endpoint_source, SettingSource::Builtin);
    }

    #[test]
    fn windows_ipc_defaults_to_the_user_pipe_without_reading_a_windows_host() {
        let runtime = PathBuf::from("/home/user/.cache/hapx/runtime");
        let resolved = resolve(
            ResolveRequest::default(),
            &FileConfig::default(),
            &runtime,
            HostOs::Windows,
            "Alice Smith",
        )
        .unwrap();
        assert_eq!(resolved.transport, Transport::Ipc);
        assert_eq!(
            resolved.endpoint,
            Endpoint::Pipe(r"\\.\pipe\hapx-lsp-host-Alice_Smith".to_owned())
        );
        assert_eq!(
            resolved.endpoint.canonical().unwrap(),
            r"pipe:\\.\pipe\hapx-lsp-host-Alice_Smith"
        );
        assert_eq!(resolved.endpoint_source, SettingSource::Builtin);

        // An explicit TCP request on Windows is still the shared loopback
        // default: the platform rule only selects the default IPC transport.
        let tcp = resolve(
            ResolveRequest {
                transport: Some(Transport::Tcp),
                endpoint: None,
            },
            &FileConfig::default(),
            &runtime,
            HostOs::Windows,
            "Alice Smith",
        )
        .unwrap();
        assert_eq!(
            tcp.endpoint,
            Endpoint::Tcp("127.0.0.1:9257".parse().unwrap())
        );
    }

    #[test]
    fn an_explicit_pipe_endpoint_round_trips_through_the_canonical_form() {
        let resolved = resolve(
            ResolveRequest {
                transport: None,
                endpoint: Some("pipe:hapx-lsp-host-proxy-user"),
            },
            &FileConfig::default(),
            Path::new("/home/user/.cache/hapx/runtime"),
            HostOs::Windows,
            "proxy-user",
        )
        .unwrap();
        assert_eq!(resolved.transport, Transport::Ipc);
        assert_eq!(
            resolved.endpoint,
            Endpoint::Pipe(r"\\.\pipe\hapx-lsp-host-proxy-user".to_owned())
        );
        assert_eq!(resolved.endpoint_source, SettingSource::CommandLine);
        assert_eq!(
            parse_endpoint(&resolved.endpoint.canonical().unwrap()).unwrap(),
            resolved.endpoint
        );
    }

    #[test]
    fn the_host_budget_keys_parse_default_and_validate() {
        let parsed = parse_file_config(
            &config(
                r#"
                [lsp_host]
                max_connections = 4
                max_concurrent_loads = 2
                max_auto_projects = 3
                max_cache_bytes = 1024
                max_memory_bytes = 268435456
                "#,
            ),
            Path::new("/tmp/config.toml"),
        )
        .expect("budget keys parse");
        let budget = parsed.host_budget().expect("a valid budget");
        assert_eq!(budget.max_connections, 4);
        assert_eq!(budget.max_concurrent_loads, 2);
        assert_eq!(budget.max_auto_projects, 3);
        assert_eq!(budget.cache_bytes, 1024);
        assert_eq!(parsed.max_memory_bytes, Some(256 * 1024 * 1024));

        let defaults = FileConfig::default().host_budget().expect("defaults");
        assert_eq!(defaults, crate::lsp::host::HostBudget::default());

        let zero = parse_file_config(
            &config("[lsp_host]\nmax_connections = 0\n"),
            Path::new("/tmp/config.toml"),
        )
        .expect_err("zero is refused while parsing");
        assert!(zero.to_string().contains("at least 1"), "{zero}");

        let negative = parse_file_config(
            &config("[lsp_host]\nmax_cache_bytes = -1\n"),
            Path::new("/tmp/config.toml"),
        )
        .expect_err("a negative byte budget is refused");
        assert!(
            negative.to_string().contains("positive integer"),
            "{negative}"
        );

        let text = parse_file_config(
            &config("[lsp_host]\nmax_auto_projects = \"many\"\n"),
            Path::new("/tmp/config.toml"),
        )
        .expect_err("a non-integer budget is refused");
        assert!(text.to_string().contains("positive integer"), "{text}");

        let tiny_memory = parse_file_config(
            &config("[lsp_host]\nmax_memory_bytes = 1048576\n"),
            Path::new("/tmp/config.toml"),
        )
        .expect_err("a tiny memory envelope would refuse every project read");
        assert!(
            tiny_memory
                .to_string()
                .contains("must be at least 8388608 bytes"),
            "{tiny_memory}"
        );

        let cache_over_total = parse_file_config(
            &config("[lsp_host]\nmax_cache_bytes = 16777216\nmax_memory_bytes = 8388608\n"),
            Path::new("/tmp/config.toml"),
        )
        .expect("the values parse independently");
        let error = cache_over_total
            .host_budget()
            .expect_err("the shared-input cap cannot exceed the process's shared-input partition");
        assert_eq!(
            error,
            "the shared host's `[lsp_host] max_cache_bytes` (16777216) exceeds the 524288-byte \
             shared-input partition of `max_memory_bytes`; lower the cache or raise the envelope"
        );

        let old_default_cache = parse_file_config(
            &config(
                "[lsp_host]\nmax_cache_bytes = 67108864\n\
                 max_memory_bytes = 536870912\n",
            ),
            Path::new("/tmp/config.toml"),
        )
        .expect("the values parse independently");
        let error = old_default_cache
            .host_budget()
            .expect_err("the old standalone default is not the 512 MiB shared partition");
        assert!(error.contains("33554432"), "{error}");
    }

    #[test]
    fn direct_endpoints_are_revalidated_before_any_side_effect() {
        let non_loopback = Endpoint::Tcp("0.0.0.0:9257".parse().unwrap());
        let error = non_loopback
            .validate(HostOs::Unix)
            .expect_err("non-loopback");
        assert!(error.to_string().contains("non-loopback"), "{error}");

        let relative = Endpoint::Unix(PathBuf::from("relative.sock"));
        let error = relative.validate(HostOs::Unix).expect_err("relative");
        assert!(error.to_string().contains("absolute"), "{error}");

        let bad_pipe = Endpoint::Pipe("not-a-pipe".to_owned());
        let error = bad_pipe.validate(HostOs::Windows).expect_err("pipe prefix");
        assert!(error.to_string().contains("full"), "{error}");

        assert!(
            Endpoint::Tcp("127.0.0.1:9257".parse().unwrap())
                .validate(HostOs::Unix)
                .is_ok()
        );
    }
}
