// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The one proxy model the CLI, Hvigor, ohpm and the emulator share.
//!
//! # Why this module exists
//!
//! An external tool otherwise inherits whatever proxy variables the caller's
//! shell exported, which is not a contract: tools disagree about variable case,
//! `all_proxy` fallback, credentials in URL userinfo, and whether they read an
//! environment variable at all. This module owns the complete model:
//!
//! * [`ProxyConfig::resolve`] is a pure function over the command line and an
//!   environment reader. It implements the single precedence order
//!   `CLI > HAPX_* > standard environment > unset`, validates every value and
//!   records deterministic case-conflict warnings.
//! * [`ProxyEndpoint`] is a validated `http://host:port` endpoint with optional
//!   Basic or NTLM credentials.
//! * [`BypassList`] is the parsed `no_proxy` list and its matching rules.
//! * [`ProxyEnvironment`] is the exact child-process environment delta
//!   ([`ProxyConfig::environment`]) a tool plan applies. Nothing here mutates
//!   the hapx process environment.
//!
//! # Credential visibility
//!
//! Credentials necessarily reach the child process in the proxy URL, because
//! that is the only interoperable interface Hvigor/ohpm/Node and the emulator
//! expose. They are never printed: `Debug`, [`ProxyConfig::describe`] and every
//! validation error are redacted, and a malformed credential-bearing URL is
//! reported without echoing the URL. `--proxy-password` is visible in the
//! process list, which is why `HAPX_PROXY_PASSWORD` is the documented form.
//!
//! # NTLM
//!
//! NTLM is a connection-oriented challenge-response protocol, not a credential
//! in a URL. [`ProxyConfig::activate`] turns an NTLM endpoint into a
//! [`ProxyPlan`] that points every tool at a loopback forwarder from
//! [`crate::ntlm`]; the forwarder performs the NTLMv2 handshake with the real
//! proxy and keeps those credentials in this process's memory. The tool still
//! authenticates to the loopback hop, with a temporary password generated per
//! forwarder, so the listener is not an anonymous local proxy. Basic and
//! anonymous endpoints are passed through unchanged.

use std::{
    ffi::OsString,
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Arc,
};

use anyhow::{Result, bail};
use base64::Engine as _;
use url::{Host, Url};
use zeroize::Zeroize;

use crate::{
    cli::ProxyAuthChoice,
    ntlm::{NtlmCredentials, NtlmForwarder, UpstreamProxy},
    process::CommandSpec,
};

/// The environment variables hapx manages on a child process.
///
/// Both spellings are set (or removed) together, so a tool that reads either
/// case sees the same endpoint. `npm_config_*` covers npm-compatible readers
/// such as ohpm; `NODE_USE_ENV_PROXY` opts Node 24's built-in HTTP clients into
/// `HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY` handling.
pub(crate) const MANAGED_ENVIRONMENT: &[&str] = &[
    "http_proxy",
    "HTTP_PROXY",
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
    "npm_config_proxy",
    "npm_config_https_proxy",
    "npm_config_noproxy",
    "NODE_USE_ENV_PROXY",
];

/// hapx's own proxy inputs never reach a child process.
///
/// `HAPX_PROXY` may carry URL userinfo and `HAPX_PROXY_PASSWORD` is a secret.
/// A tool has no use for any of them: the plan has already resolved and routed
/// the endpoint, and keeping them would expose the password through every
/// child's environment (hvigor/node, ohpm, the emulator, hdc).
pub(crate) const HAPX_ENVIRONMENT: &[&str] = &[
    "HAPX_PROXY",
    "HAPX_PROXY_AUTH",
    "HAPX_PROXY_USER",
    "HAPX_PROXY_PASSWORD",
    "HAPX_PROXY_DOMAIN",
    "HAPX_NO_PROXY",
];

const HAPX_PROXY: &str = "HAPX_PROXY";
const HAPX_PROXY_AUTH: &str = "HAPX_PROXY_AUTH";
const HAPX_PROXY_USER: &str = "HAPX_PROXY_USER";
const HAPX_PROXY_PASSWORD: &str = "HAPX_PROXY_PASSWORD";
const HAPX_PROXY_DOMAIN: &str = "HAPX_PROXY_DOMAIN";
const HAPX_NO_PROXY: &str = "HAPX_NO_PROXY";

const DEFAULT_HTTP_PORT: u16 = 80;
const MAX_URL_LENGTH: usize = 4096;
const MAX_USER_LENGTH: usize = 512;
const MAX_PASSWORD_LENGTH: usize = 1024;
const MAX_DOMAIN_LENGTH: usize = 255;

/// Where a proxy configuration came from. The source is diagnostic only; it
/// never changes how the endpoint is applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProxySource {
    CommandLine,
    HapxEnvironment,
    StandardEnvironment,
}

impl ProxySource {
    fn describe(self) -> &'static str {
        match self {
            Self::CommandLine => "command line",
            Self::HapxEnvironment => "HAPX_* environment",
            Self::StandardEnvironment => "standard environment",
        }
    }
}

/// The resolved proxy state for one hapx process.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) enum ProxyConfig {
    /// Nothing configured: the child inherits its parent environment unchanged.
    #[default]
    Unset,
    /// An explicit `--no-proxy`/`HAPX_NO_PROXY` removed every managed variable.
    Disabled { source: ProxyDisableSource },
    /// At least one protocol has an endpoint.
    Enabled(Box<ProxySettings>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProxyDisableSource {
    CommandLine,
    HapxEnvironment,
}

/// One resolved endpoint pair plus the bypass list.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProxySettings {
    pub(crate) http: Option<ProxyEndpoint>,
    pub(crate) https: Option<ProxyEndpoint>,
    pub(crate) bypass: BypassList,
    pub(crate) source: ProxySource,
    /// Deterministic diagnostics for conflicting case variants. Values are
    /// deliberately absent.
    pub(crate) warnings: Vec<String>,
}

impl ProxyConfig {
    /// Resolve the command line and environment into the one model.
    ///
    /// `env` is an injected reader so tests never depend on the real process
    /// environment and production code reads it exactly once.
    pub(crate) fn resolve(
        cli: &crate::cli::ProxyArgs,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        if cli.no_proxy {
            let other = cli.proxy.is_some()
                || cli.proxy_auth.is_some()
                || cli.proxy_user.is_some()
                || cli.proxy_password.is_some()
                || cli.proxy_domain.is_some();
            if other {
                bail!(
                    "--no-proxy cannot be combined with --proxy, --proxy-auth, --proxy-user, --proxy-password or --proxy-domain"
                );
            }
            return Ok(Self::Disabled {
                source: ProxyDisableSource::CommandLine,
            });
        }

        let mut warnings = Vec::new();

        if cli.proxy.is_some()
            || cli.proxy_auth.is_some()
            || cli.proxy_user.is_some()
            || cli.proxy_password.is_some()
            || cli.proxy_domain.is_some()
        {
            let url = cli
                .proxy
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("--proxy-user, --proxy-password, --proxy-auth and --proxy-domain require --proxy"))?;
            let endpoint = endpoint_from_parts(
                url,
                cli.proxy_auth,
                cli.proxy_user.as_deref(),
                cli.proxy_password.as_deref(),
                cli.proxy_domain.as_deref(),
                "command line",
            )?;
            let bypass = BypassList::parse(
                &read_case(env, "no_proxy", "NO_PROXY", &mut warnings).unwrap_or_default(),
            )?;
            return Ok(Self::Enabled(Box::new(ProxySettings {
                http: Some(endpoint.clone()),
                https: Some(endpoint),
                bypass,
                source: ProxySource::CommandLine,
                warnings,
            })));
        }

        let hapx_configured = env_value(env, HAPX_PROXY).is_some()
            || env_value(env, HAPX_PROXY_AUTH).is_some()
            || env_value(env, HAPX_PROXY_USER).is_some()
            || env_value(env, HAPX_PROXY_PASSWORD).is_some()
            || env_value(env, HAPX_PROXY_DOMAIN).is_some();

        if parse_hapx_no_proxy(env)? == Some(true) {
            if hapx_configured {
                bail!("HAPX_NO_PROXY cannot be combined with HAPX_PROXY* variables");
            }
            return Ok(Self::Disabled {
                source: ProxyDisableSource::HapxEnvironment,
            });
        }

        if hapx_configured {
            let bypass = BypassList::parse(
                &read_case(env, "no_proxy", "NO_PROXY", &mut warnings).unwrap_or_default(),
            )?;
            let url = env_value(env, HAPX_PROXY).ok_or_else(|| {
                anyhow::anyhow!(
                    "HAPX_PROXY_AUTH, HAPX_PROXY_USER, HAPX_PROXY_PASSWORD and HAPX_PROXY_DOMAIN require HAPX_PROXY"
                )
            })?;
            let auth =
                parse_auth_choice(env_value(env, HAPX_PROXY_AUTH).as_deref(), HAPX_PROXY_AUTH)?;
            let endpoint = endpoint_from_parts(
                &url,
                auth,
                env_value(env, HAPX_PROXY_USER).as_deref(),
                env_value(env, HAPX_PROXY_PASSWORD).as_deref(),
                env_value(env, HAPX_PROXY_DOMAIN).as_deref(),
                HAPX_PROXY,
            )?;
            return Ok(Self::Enabled(Box::new(ProxySettings {
                http: Some(endpoint.clone()),
                https: Some(endpoint),
                bypass,
                source: ProxySource::HapxEnvironment,
                warnings,
            })));
        }

        let http = standard_endpoint(env, "http_proxy", "HTTP_PROXY", &mut warnings)?;
        let https = standard_endpoint(env, "https_proxy", "HTTPS_PROXY", &mut warnings)?;
        let all = standard_endpoint(env, "all_proxy", "ALL_PROXY", &mut warnings)?;
        if http.is_none() && https.is_none() && all.is_none() {
            return Ok(Self::Unset);
        }
        let bypass = BypassList::parse(
            &read_case(env, "no_proxy", "NO_PROXY", &mut warnings).unwrap_or_default(),
        )?;
        let http = http.or_else(|| all.clone());
        let https = https.or(all);
        Ok(Self::Enabled(Box::new(ProxySettings {
            http,
            https,
            bypass,
            source: ProxySource::StandardEnvironment,
            warnings,
        })))
    }

    /// Activate the model: start one loopback NTLM forwarder per distinct NTLM
    /// endpoint and replace that endpoint with the forwarder's Basic-authenticated
    /// loopback URL.
    ///
    /// Non-NTLM configurations are returned unchanged, so Basic and anonymous
    /// plans keep their previous byte-for-byte behavior. Starting the
    /// forwarder here (before any tool plan is built) is what makes a bind
    /// failure a startup error rather than a silent direct connection.
    pub(crate) fn activate(self) -> Result<ProxyPlan> {
        let ProxyConfig::Enabled(mut settings) = self.clone() else {
            return Ok(ProxyPlan {
                routed: self.clone(),
                configured: self,
                forwarders: Arc::new(Vec::new()),
            });
        };
        let bypass = settings.bypass.clone();
        let mut forwarders = Vec::new();
        let mut replacements: Vec<(ProxyEndpoint, ProxyEndpoint)> = Vec::new();
        for endpoint in [settings.http.as_ref(), settings.https.as_ref()]
            .into_iter()
            .flatten()
        {
            if !endpoint.auth.is_ntlm() {
                continue;
            }
            if replacements
                .iter()
                .any(|(configured, _)| configured == endpoint)
            {
                continue;
            }
            let ProxyAuth::Ntlm(credentials) = &endpoint.auth else {
                unreachable!("the endpoint was checked to be NTLM");
            };
            let forwarder = NtlmForwarder::start(
                UpstreamProxy::new(endpoint.authority()),
                credentials.clone(),
                bypass.clone(),
            )?;
            let routed =
                ProxyEndpoint::parse(&forwarder.child_url(), "the loopback NTLM forwarder")?;
            replacements.push((endpoint.clone(), routed));
            forwarders.push(forwarder);
        }
        for slot in [&mut settings.http, &mut settings.https] {
            let Some(endpoint) = slot else {
                continue;
            };
            if let Some((_, routed)) = replacements
                .iter()
                .find(|(configured, _)| configured == endpoint)
            {
                *slot = Some(routed.clone());
            }
        }
        Ok(ProxyPlan {
            routed: ProxyConfig::Enabled(settings),
            configured: self,
            forwarders: Arc::new(forwarders),
        })
    }

    /// The exact environment delta a tool plan applies to one child process.
    ///
    /// This function is pure and never mutates the hapx process environment.
    pub(crate) fn environment(&self) -> ProxyEnvironment {
        let mut environment = ProxyEnvironment::default();
        // hapx's inputs are removed unconditionally, including when proxying is
        // disabled: they are never part of a child's contract.
        for name in HAPX_ENVIRONMENT {
            environment.remove(name);
        }
        match self {
            Self::Unset => {}
            Self::Disabled { .. } => {
                for name in MANAGED_ENVIRONMENT {
                    environment.remove(name);
                }
            }
            Self::Enabled(settings) => {
                let http = settings.http.as_ref().map(ProxyEndpoint::child_url);
                let https = settings.https.as_ref().map(ProxyEndpoint::child_url);
                set_or_remove(
                    &mut environment,
                    "http_proxy",
                    "HTTP_PROXY",
                    http.as_deref(),
                );
                set_or_remove(
                    &mut environment,
                    "https_proxy",
                    "HTTPS_PROXY",
                    https.as_deref(),
                );
                let shared = match (&settings.http, &settings.https) {
                    (Some(http), Some(https)) if http == https => Some(http.child_url()),
                    _ => None,
                };
                set_or_remove(
                    &mut environment,
                    "all_proxy",
                    "ALL_PROXY",
                    shared.as_deref(),
                );
                match settings.bypass.as_env_value() {
                    Some(value) => {
                        environment.set("no_proxy", value.clone());
                        environment.set("NO_PROXY", value.clone());
                        environment.set("npm_config_noproxy", value);
                    }
                    None => {
                        environment.remove("no_proxy");
                        environment.remove("NO_PROXY");
                        environment.remove("npm_config_noproxy");
                    }
                }
                match http {
                    Some(value) => {
                        environment.set("npm_config_proxy", value);
                    }
                    None => environment.remove("npm_config_proxy"),
                }
                match https {
                    Some(value) => {
                        environment.set("npm_config_https_proxy", value);
                    }
                    None => environment.remove("npm_config_https_proxy"),
                }
                if settings.http.is_some() || settings.https.is_some() {
                    environment.set("NODE_USE_ENV_PROXY", "1".to_owned());
                } else {
                    environment.remove("NODE_USE_ENV_PROXY");
                }
            }
        }
        environment
    }

    /// Apply the model to one command plan.
    pub(crate) fn apply_to(&self, spec: &mut CommandSpec) {
        self.environment().apply_to(spec);
    }

    /// The single `-http_proxy` argument the emulator accepts.
    ///
    /// The tool exposes one proxy option, not a per-protocol pair. A
    /// configuration that genuinely uses different HTTP and HTTPS endpoints
    /// therefore cannot be represented and is refused instead of silently
    /// sending HTTPS traffic to the HTTP endpoint.
    pub(crate) fn emulator_proxy(&self) -> Result<Option<String>> {
        let Self::Enabled(settings) = self else {
            return Ok(None);
        };
        match (&settings.http, &settings.https) {
            (Some(http), Some(https)) if http != https => bail!(
                "the emulator accepts a single proxy endpoint, but http_proxy and https_proxy differ; \
                 use --proxy/HAPX_PROXY or set both standard variables to the same endpoint"
            ),
            (Some(endpoint), _) | (_, Some(endpoint)) => Ok(Some(endpoint.child_url())),
            (None, None) => Ok(None),
        }
    }

    /// Sanitized lines for `--verbose`; never includes a password.
    pub(crate) fn describe(&self) -> Vec<String> {
        match self {
            Self::Unset => vec!["proxy: not configured".to_owned()],
            Self::Disabled { source } => vec![format!(
                "proxy: disabled by {}",
                match source {
                    ProxyDisableSource::CommandLine => "--no-proxy",
                    ProxyDisableSource::HapxEnvironment => HAPX_NO_PROXY,
                }
            )],
            Self::Enabled(settings) => {
                let mut lines = vec![format!("proxy source: {}", settings.source.describe())];
                for (protocol, endpoint) in [("http", &settings.http), ("https", &settings.https)] {
                    if let Some(endpoint) = endpoint {
                        lines.push(format!(
                            "proxy {protocol}: {} ({})",
                            endpoint.sanitized_url(),
                            endpoint.auth.describe()
                        ));
                    }
                }
                if let Some(bypass) = settings.bypass.as_env_value() {
                    lines.push(format!("proxy bypass: {bypass}"));
                }
                lines.extend(
                    settings
                        .warnings
                        .iter()
                        .map(|warning| format!("proxy warning: {warning}")),
                );
                lines
            }
        }
    }
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.describe().join("; "))
    }
}

/// The activated proxy plan every command consumes.
///
/// `routed` is what child tools see (NTLM endpoints already replaced by the
/// loopback forwarder); `configured` is the user's model, kept for redacted
/// diagnostics; `forwarders` owns the running listeners. Cloning the plan is
/// cheap and shares the forwarders, so a detached emulator helper or a
/// `Context::without_verbose` copy cannot stop a listener the parent still
/// needs. Dropping the last plan stops them.
#[derive(Clone)]
pub(crate) struct ProxyPlan {
    routed: ProxyConfig,
    configured: ProxyConfig,
    forwarders: Arc<Vec<NtlmForwarder>>,
}

impl Default for ProxyPlan {
    fn default() -> Self {
        Self {
            routed: ProxyConfig::Unset,
            configured: ProxyConfig::Unset,
            forwarders: Arc::new(Vec::new()),
        }
    }
}

impl ProxyPlan {
    /// The exact environment delta a tool plan applies to one child process.
    pub(crate) fn environment(&self) -> ProxyEnvironment {
        self.routed.environment()
    }

    /// Apply the plan to one command spec.
    pub(crate) fn apply_to(&self, spec: &mut CommandSpec) {
        self.routed.apply_to(spec);
    }

    /// The single `-http_proxy` argument the emulator accepts.
    pub(crate) fn emulator_proxy(&self) -> Result<Option<String>> {
        self.routed.emulator_proxy()
    }

    /// Whether tools reach the proxy through an in-process NTLM forwarder.
    ///
    /// The forwarder lives exactly as long as this hapx process. A detached
    /// child that must keep using the proxy after hapx returns (the background
    /// emulator start) therefore cannot use it; callers refuse explicitly
    /// instead of handing the child a URL that dies with hapx.
    pub(crate) fn uses_ntlm_forwarder(&self) -> bool {
        !self.forwarders.is_empty()
    }

    /// The route hapx's own HTTP client must use for one URL.
    ///
    /// This is the same `routed` endpoint and the same [`BypassList`] the child
    /// tools receive, so hapx and the tools cannot disagree about `no_proxy` or
    /// about which proxy serves which scheme. An NTLM endpoint is already the
    /// loopback forwarder here, which is why hapx's client never implements a
    /// second NTLM handshake.
    pub(crate) fn route_for(&self, scheme: &str, host: &str, port: u16) -> ProxyRoute {
        let ProxyConfig::Enabled(settings) = &self.routed else {
            return ProxyRoute::Direct;
        };
        if settings.bypass.matches(host, port) {
            return ProxyRoute::Direct;
        }
        let endpoint = match scheme {
            "http" => settings.http.as_ref(),
            "https" => settings.https.as_ref(),
            _ => None,
        };
        endpoint
            .cloned()
            .map_or(ProxyRoute::Direct, ProxyRoute::Proxy)
    }

    /// Sanitized lines for `--verbose`; never includes a password or a user.
    pub(crate) fn describe(&self) -> Vec<String> {
        let mut lines = self.configured.describe();
        for forwarder in self.forwarders.iter() {
            lines.push(format!("proxy NTLM forwarder: {}", forwarder.url()));
        }
        lines
    }
}

impl fmt::Debug for ProxyPlan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.describe().join("; "))
    }
}

/// The route for one URL: direct, or one resolved proxy endpoint.
#[derive(Clone)]
pub(crate) enum ProxyRoute {
    Direct,
    Proxy(ProxyEndpoint),
}

/// A validated proxy endpoint.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProxyEndpoint {
    host: ProxyHost,
    port: u16,
    auth: ProxyAuth,
}

impl ProxyEndpoint {
    fn parse(raw: &str, label: &str) -> Result<Self> {
        if raw.is_empty() {
            bail!("the proxy URL from {label} must not be empty");
        }
        if raw.len() > MAX_URL_LENGTH {
            bail!("the proxy URL from {label} is too long");
        }
        let url = Url::parse(raw).map_err(|_| {
            anyhow::anyhow!("the proxy URL from {label} is not a valid http:// URL")
        })?;
        if url.scheme() != "http" {
            bail!(
                "the proxy URL from {label} must use the http scheme; TLS to the proxy is not supported"
            );
        }
        if url.query().is_some() || url.fragment().is_some() || url.path() != "/" {
            bail!("the proxy URL from {label} must not contain a path, query or fragment");
        }
        let host = match url.host() {
            Some(Host::Domain(domain)) => {
                if !valid_domain(domain) {
                    bail!("the proxy host from {label} is not a valid domain name");
                }
                ProxyHost::Domain(domain.trim_end_matches('.').to_ascii_lowercase())
            }
            Some(Host::Ipv4(address)) => ProxyHost::Ipv4(address),
            Some(Host::Ipv6(address)) => ProxyHost::Ipv6(address),
            None => bail!("the proxy URL from {label} has no host"),
        };
        let port = url.port().unwrap_or(DEFAULT_HTTP_PORT);
        if port == 0 {
            bail!("the proxy port from {label} must be between 1 and 65535");
        }
        let auth = match (url.username(), url.password()) {
            ("", None) => ProxyAuth::None,
            ("", Some(_)) => bail!("the proxy URL from {label} has a password without a user"),
            (user, None) => {
                let _ = user;
                bail!("the proxy URL from {label} has a user without a password")
            }
            (user, Some(password)) => {
                let user = percent_decode(user)
                    .map_err(|_| anyhow::anyhow!("the proxy user name from {label} is invalid"))?;
                let password = percent_decode(password)
                    .map_err(|_| anyhow::anyhow!("the proxy password from {label} is invalid"))?;
                ProxyAuth::Basic(BasicCredentials::validate(&user, &password, label)?)
            }
        };
        Ok(Self { host, port, auth })
    }

    /// The URL a child process sees, with percent-encoded userinfo.
    pub(crate) fn child_url(&self) -> String {
        match &self.auth {
            // NTLM never reaches a child: `activate` replaces the endpoint with
            // the loopback forwarder before any plan is built.
            ProxyAuth::None | ProxyAuth::Ntlm(_) => self.sanitized_url(),
            ProxyAuth::Basic(credentials) => format!(
                "http://{}:{}@{}",
                percent_encode(&credentials.user),
                percent_encode(&credentials.password),
                self.authority()
            ),
        }
    }

    /// The preemptive `Proxy-Authorization` value for an HTTP proxy request.
    ///
    /// `ureq` adds proxy credentials only to CONNECT requests; a plain HTTP
    /// request needs this header explicitly. The caller must not attach it to
    /// direct requests or to anything tunneled to the target.
    pub(crate) fn basic_authorization(&self) -> Option<String> {
        let ProxyAuth::Basic(credentials) = &self.auth else {
            return None;
        };
        let mut text = format!("{}:{}", credentials.user, credentials.password);
        let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        text.zeroize();
        Some(format!("Basic {encoded}"))
    }

    /// The same endpoint without credentials, for diagnostics.
    pub(crate) fn sanitized_url(&self) -> String {
        format!("http://{}", self.authority())
    }

    fn authority(&self) -> String {
        format!("{}:{}", self.host.authority(), self.port)
    }
}

impl fmt::Debug for ProxyEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.sanitized_url())
    }
}

#[derive(Clone, PartialEq, Eq)]
enum ProxyHost {
    Domain(String),
    Ipv4(Ipv4Addr),
    Ipv6(Ipv6Addr),
}

impl ProxyHost {
    fn authority(&self) -> String {
        match self {
            Self::Domain(domain) => domain.clone(),
            Self::Ipv4(address) => address.to_string(),
            Self::Ipv6(address) => format!("[{address}]"),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum ProxyAuth {
    None,
    Basic(BasicCredentials),
    Ntlm(NtlmCredentials),
}

impl fmt::Debug for ProxyAuth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.describe())
    }
}

impl ProxyAuth {
    fn is_ntlm(&self) -> bool {
        matches!(self, Self::Ntlm(_))
    }

    fn describe(&self) -> &'static str {
        match self {
            Self::None => "anonymous",
            Self::Basic(_) => "basic auth",
            Self::Ntlm(_) => "ntlm auth (NTLMv2 via a loopback forwarder)",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct BasicCredentials {
    user: String,
    password: String,
}

impl BasicCredentials {
    fn validate(user: &str, password: &str, label: &str) -> Result<Self> {
        let user = validate_credential(user, "user name", MAX_USER_LENGTH, label)?;
        let password = validate_credential(password, "password", MAX_PASSWORD_LENGTH, label)?;
        Ok(Self { user, password })
    }
}

impl Drop for BasicCredentials {
    fn drop(&mut self) {
        self.user.zeroize();
        self.password.zeroize();
    }
}

/// Parse and validate an endpoint from a URL plus explicit credential flags.
fn endpoint_from_parts(
    raw_url: &str,
    auth: Option<ProxyAuthChoice>,
    user: Option<&str>,
    password: Option<&str>,
    domain: Option<&str>,
    label: &str,
) -> Result<ProxyEndpoint> {
    let mut endpoint = ProxyEndpoint::parse(raw_url, label)?;
    if !matches!(endpoint.auth, ProxyAuth::None) {
        if user.is_some() || password.is_some() || domain.is_some() {
            bail!(
                "the proxy URL from {label} already contains credentials; \
                 do not combine URL userinfo with --proxy-user/--proxy-password or HAPX_PROXY_USER/HAPX_PROXY_PASSWORD"
            );
        }
        // URL userinfo is Basic by construction. Asking for Basic adds nothing
        // and is accepted; asking for NTLM would silently reinterpret the URL,
        // so the caller must state explicit credentials instead.
        if matches!(auth, Some(ProxyAuthChoice::Ntlm)) {
            bail!(
                "the proxy URL from {label} contains Basic userinfo; NTLM requires explicit \
                 credentials without URL userinfo"
            );
        }
        return Ok(endpoint);
    }
    endpoint.auth = resolve_auth(auth, user, password, domain, label)?;
    Ok(endpoint)
}

fn resolve_auth(
    auth: Option<ProxyAuthChoice>,
    user: Option<&str>,
    password: Option<&str>,
    domain: Option<&str>,
    label: &str,
) -> Result<ProxyAuth> {
    match auth {
        Some(ProxyAuthChoice::Ntlm) => {
            let (user, password) = require_credentials(user, password, label)?;
            let domain = domain
                .map(|domain| validate_domain(domain, label))
                .transpose()?;
            Ok(ProxyAuth::Ntlm(NtlmCredentials {
                user,
                password,
                domain,
            }))
        }
        Some(ProxyAuthChoice::Basic) => {
            if domain.is_some() {
                bail!("a proxy domain requires --proxy-auth ntlm");
            }
            let (user, password) = require_credentials(user, password, label)?;
            Ok(ProxyAuth::Basic(BasicCredentials { user, password }))
        }
        None => {
            if let Some(domain) = domain {
                let _ = domain;
                bail!("a proxy domain requires --proxy-auth ntlm");
            }
            match (user, password) {
                (None, None) => Ok(ProxyAuth::None),
                _ => {
                    let (user, password) = require_credentials(user, password, label)?;
                    Ok(ProxyAuth::Basic(BasicCredentials { user, password }))
                }
            }
        }
    }
}

fn require_credentials(
    user: Option<&str>,
    password: Option<&str>,
    label: &str,
) -> Result<(String, String)> {
    let user = match user {
        Some(user) => validate_credential(user, "user name", MAX_USER_LENGTH, label)?,
        None => bail!("proxy authentication from {label} requires a user name"),
    };
    let password = match password {
        Some(password) => validate_credential(password, "password", MAX_PASSWORD_LENGTH, label)?,
        None => bail!("proxy authentication from {label} requires a password"),
    };
    Ok((user, password))
}

fn validate_credential(value: &str, what: &str, limit: usize, label: &str) -> Result<String> {
    if value.is_empty() {
        bail!("the proxy {what} from {label} must not be empty");
    }
    if value.chars().count() > limit {
        bail!("the proxy {what} from {label} is too long");
    }
    if value.chars().any(char::is_control) {
        bail!("the proxy {what} from {label} must not contain control characters");
    }
    Ok(value.to_owned())
}

fn validate_domain(value: &str, label: &str) -> Result<String> {
    if value.is_empty() {
        bail!("the proxy domain from {label} must not be empty");
    }
    if value.len() > MAX_DOMAIN_LENGTH {
        bail!("the proxy domain from {label} is too long");
    }
    if value.chars().any(|character| {
        !(character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_'))
    }) {
        bail!(
            "the proxy domain from {label} may contain only ASCII letters, digits, '.', '-' and '_'"
        );
    }
    Ok(value.to_owned())
}

fn parse_auth_choice(value: Option<&str>, label: &str) -> Result<Option<ProxyAuthChoice>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.eq_ignore_ascii_case("basic") {
        return Ok(Some(ProxyAuthChoice::Basic));
    }
    if value.eq_ignore_ascii_case("ntlm") {
        return Ok(Some(ProxyAuthChoice::Ntlm));
    }
    bail!("{label} must be 'basic' or 'ntlm'")
}

fn parse_hapx_no_proxy(env: &dyn Fn(&str) -> Option<String>) -> Result<Option<bool>> {
    let Some(value) = env_value(env, HAPX_NO_PROXY) else {
        return Ok(None);
    };
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(Some(true)),
        "0" | "false" | "no" | "off" => Ok(Some(false)),
        _ => bail!("{HAPX_NO_PROXY} must be one of 1/true/yes/on or 0/false/no/off"),
    }
}

fn standard_endpoint(
    env: &dyn Fn(&str) -> Option<String>,
    lower: &str,
    upper: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<ProxyEndpoint>> {
    let Some(value) = read_case(env, lower, upper, warnings) else {
        return Ok(None);
    };
    if value.starts_with("socks") {
        bail!("SOCKS proxies are not supported; configure an http:// proxy");
    }
    Ok(Some(ProxyEndpoint::parse(&value, lower)?))
}

/// Read a lower/upper-case variable pair, preferring the lower-case spelling.
fn read_case(
    env: &dyn Fn(&str) -> Option<String>,
    lower: &str,
    upper: &str,
    warnings: &mut Vec<String>,
) -> Option<String> {
    match (env_value(env, lower), env_value(env, upper)) {
        (Some(lower_value), Some(upper_value)) => {
            if lower_value != upper_value {
                warnings.push(format!(
                    "ignoring {upper} because both it and {lower} are set; {lower} wins"
                ));
            }
            Some(lower_value)
        }
        (Some(lower_value), None) => Some(lower_value),
        (None, Some(upper_value)) => Some(upper_value),
        (None, None) => None,
    }
}

/// An empty variable is "not set": shells routinely export empty defaults.
fn env_value(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    env(name).filter(|value| !value.is_empty())
}

/// The parsed `no_proxy` list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BypassList {
    rules: Vec<BypassRule>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum BypassRule {
    Any,
    /// A domain rule. `leading_dot` records whether the caller wrote
    /// `.example.com` or `*.example.com`: the canonical export preserves that
    /// spelling because some tools (notably ohpm 26.0.0.630) treat only the
    /// dotted form as a suffix match, while `example.com` matches exactly.
    Domain {
        host: String,
        leading_dot: bool,
    },
    HostPort(String, u16),
    Ip(IpAddr),
    IpPort(IpAddr, u16),
    Cidr(IpAddr, u8),
}

impl BypassList {
    /// Parse comma/whitespace separated entries.
    ///
    /// Accepted forms: `*`, `host`, `.domain`, `host:port`, an IPv4/IPv6
    /// address (brackets optional for IPv6), `[ipv6]:port`, and IPv4/IPv6
    /// CIDR. A scheme or path is rejected: this list is not a URL list.
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        let mut rules = Vec::new();
        for entry in raw
            .split([',', ' ', '\t', '\n', '\r'])
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
        {
            rules.push(BypassRule::parse(entry)?);
        }
        Ok(Self { rules })
    }

    /// Whether `host:port` bypasses the proxy.
    ///
    /// External tools perform their own matching from the exported `NO_PROXY`
    /// value. This matcher is the normative oracle for the documented rules
    /// and the rule the NTLM forwarder applies itself, so a tool that ignores
    /// `no_proxy` cannot send an internal host through the enterprise proxy.
    pub(crate) fn matches(&self, host: &str, port: u16) -> bool {
        let host = host
            .trim_matches(|character| matches!(character, '[' | ']'))
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let ip = host.parse::<IpAddr>().ok();
        self.rules.iter().any(|rule| match rule {
            BypassRule::Any => true,
            BypassRule::Domain { host: domain, .. } => {
                host == *domain || host.ends_with(&format!(".{domain}"))
            }
            BypassRule::HostPort(rule_host, rule_port) => host == *rule_host && port == *rule_port,
            BypassRule::Ip(rule_ip) => ip == Some(*rule_ip),
            BypassRule::IpPort(rule_ip, rule_port) => ip == Some(*rule_ip) && port == *rule_port,
            BypassRule::Cidr(network, prefix) => {
                ip.is_some_and(|ip| ip_in_cidr(ip, *network, *prefix))
            }
        })
    }

    /// The canonical value exported as `no_proxy`/`NO_PROXY`, or `None` when
    /// the list is empty.
    pub(crate) fn as_env_value(&self) -> Option<String> {
        if self.rules.is_empty() {
            return None;
        }
        Some(
            self.rules
                .iter()
                .map(BypassRule::as_text)
                .collect::<Vec<_>>()
                .join(","),
        )
    }
}

impl BypassRule {
    fn parse(entry: &str) -> Result<Self> {
        if entry == "*" {
            return Ok(Self::Any);
        }
        if entry.contains("://") {
            bail!("no_proxy entry '{entry}' is not a URL; use host, host:port or CIDR");
        }
        if entry.starts_with('[') {
            let close = entry.find(']').ok_or_else(|| {
                anyhow::anyhow!("no_proxy entry '{entry}' has an unterminated IPv6 bracket")
            })?;
            let address = &entry[1..close];
            let ip = address.parse::<IpAddr>().map_err(|_| {
                anyhow::anyhow!("no_proxy entry '{entry}' is not a valid IP address")
            })?;
            if !ip.is_ipv6() {
                bail!("no_proxy entry '{entry}' must bracket only an IPv6 address");
            }
            let rest = &entry[close + 1..];
            if rest.is_empty() {
                return Ok(Self::Ip(ip));
            }
            if let Some(prefix) = rest.strip_prefix('/') {
                let prefix = prefix.parse::<u8>().map_err(|_| {
                    anyhow::anyhow!("no_proxy entry '{entry}' has an invalid CIDR prefix")
                })?;
                if prefix > 128 {
                    bail!("no_proxy entry '{entry}' has a CIDR prefix greater than 128");
                }
                return Ok(Self::Cidr(ip, prefix));
            }
            let port = rest.strip_prefix(':').ok_or_else(|| {
                anyhow::anyhow!("no_proxy entry '{entry}' has trailing text after the bracket")
            })?;
            return Ok(Self::IpPort(ip, parse_port(port, entry)?));
        }
        if entry.contains('/') {
            let (address, prefix) = entry
                .split_once('/')
                .ok_or_else(|| anyhow::anyhow!("no_proxy entry '{entry}' is not valid CIDR"))?;
            let ip = address.parse::<IpAddr>().map_err(|_| {
                anyhow::anyhow!("no_proxy entry '{entry}' has an invalid network address")
            })?;
            let prefix = prefix.parse::<u8>().map_err(|_| {
                anyhow::anyhow!("no_proxy entry '{entry}' has an invalid CIDR prefix")
            })?;
            let maximum = if ip.is_ipv4() { 32 } else { 128 };
            if prefix > maximum {
                bail!("no_proxy entry '{entry}' has a CIDR prefix greater than {maximum}");
            }
            return Ok(Self::Cidr(ip, prefix));
        }
        if let Ok(ip) = entry.parse::<IpAddr>() {
            return Ok(Self::Ip(ip));
        }
        if let Some((host, port)) = entry.rsplit_once(':')
            && !host.is_empty()
            && port.chars().all(|character| character.is_ascii_digit())
        {
            let host = normalize_domain(host, entry)?;
            return Ok(Self::HostPort(host, parse_port(port, entry)?));
        }
        // `.example.com` and `*.example.com` are the same suffix rule. The
        // canonical export keeps the leading dot: ohpm 26.0.0.630 only matches
        // subdomains for the dotted form, so normalizing the dot away would
        // silently stop bypassing `build.corp.example` there.
        let (domain, leading_dot) = if let Some(domain) = entry.strip_prefix("*.") {
            (domain, true)
        } else if let Some(domain) = entry.strip_prefix('.') {
            (domain, true)
        } else {
            (entry, false)
        };
        Ok(Self::Domain {
            host: normalize_domain(domain, entry)?,
            leading_dot,
        })
    }

    fn as_text(&self) -> String {
        match self {
            Self::Any => "*".to_owned(),
            Self::Domain { host, leading_dot } => {
                if *leading_dot {
                    format!(".{host}")
                } else {
                    host.clone()
                }
            }
            Self::HostPort(host, port) => format!("{host}:{port}"),
            Self::Ip(ip) => ip.to_string(),
            Self::IpPort(ip, port) => match ip {
                IpAddr::V4(address) => format!("{address}:{port}"),
                IpAddr::V6(address) => format!("[{address}]:{port}"),
            },
            Self::Cidr(ip, prefix) => format!("{ip}/{prefix}"),
        }
    }
}

fn normalize_domain(host: &str, entry: &str) -> Result<String> {
    let host = host.trim_start_matches('.').trim_end_matches('.');
    if host.is_empty() || !valid_domain(host) {
        bail!("no_proxy entry '{entry}' is not a valid host name");
    }
    Ok(host.to_ascii_lowercase())
}

fn parse_port(value: &str, entry: &str) -> Result<u16> {
    let port = value
        .parse::<u16>()
        .map_err(|_| anyhow::anyhow!("no_proxy entry '{entry}' has an invalid port"))?;
    if port == 0 {
        bail!("no_proxy entry '{entry}' has a port outside 1..=65535");
    }
    Ok(port)
}

fn ip_in_cidr(ip: IpAddr, network: IpAddr, prefix: u8) -> bool {
    match (ip, network) {
        (IpAddr::V4(ip), IpAddr::V4(network)) => {
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(prefix))
            };
            (u32::from(ip) & mask) == (u32::from(network) & mask)
        }
        (IpAddr::V6(ip), IpAddr::V6(network)) => {
            let mask = if prefix == 0 {
                0
            } else {
                u128::MAX << (128 - u32::from(prefix))
            };
            (u128::from(ip) & mask) == (u128::from(network) & mask)
        }
        _ => false,
    }
}

fn valid_domain(domain: &str) -> bool {
    let domain = domain.trim_end_matches('.');
    if domain.is_empty() || domain.len() > 253 {
        return false;
    }
    domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
            })
    })
}

/// The child-process environment delta for one proxy model.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct ProxyEnvironment {
    pub(crate) variables: Vec<(OsString, OsString)>,
    pub(crate) removals: Vec<OsString>,
}

impl ProxyEnvironment {
    fn set(&mut self, key: &str, value: String) {
        self.removals.retain(|existing| existing != key);
        self.variables.retain(|(existing, _)| existing != key);
        self.variables
            .push((OsString::from(key), OsString::from(value)));
    }

    fn remove(&mut self, key: &str) {
        self.variables.retain(|(existing, _)| existing != key);
        if !self.removals.iter().any(|existing| existing == key) {
            self.removals.push(OsString::from(key));
        }
    }

    /// Apply this delta to a plan. Removals run before assignments, so an
    /// inherited variable can never coexist with the resolved one.
    pub(crate) fn apply_to(&self, spec: &mut CommandSpec) {
        for key in &self.removals {
            spec.env_remove.push(key.clone());
        }
        for (key, value) in &self.variables {
            spec.env.retain(|(existing, _)| existing != key);
            spec.env.push((key.clone(), value.clone()));
        }
    }
}

impl fmt::Debug for ProxyEnvironment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProxyEnvironment")
            .field(
                "variables",
                &self
                    .variables
                    .iter()
                    .map(|(key, _)| key)
                    .collect::<Vec<_>>(),
            )
            .field("removals", &self.removals)
            .finish()
    }
}

fn set_or_remove(
    environment: &mut ProxyEnvironment,
    lower: &str,
    upper: &str,
    value: Option<&str>,
) {
    match value {
        Some(value) => {
            environment.set(lower, value.to_owned());
            environment.set(upper, value.to_owned());
        }
        None => {
            environment.remove(lower);
            environment.remove(upper);
        }
    }
}

/// RFC 3986 unreserved characters; everything else is percent-encoded.
fn percent_encode(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(*byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

fn percent_decode(value: &str) -> Result<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = bytes
                .get(index + 1)
                .and_then(|byte| hex_value(*byte))
                .ok_or_else(|| anyhow::anyhow!("invalid percent escape"))?;
            let low = bytes
                .get(index + 2)
                .and_then(|byte| hex_value(*byte))
                .ok_or_else(|| anyhow::anyhow!("invalid percent escape"))?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| anyhow::anyhow!("credentials are not valid UTF-8"))
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        io::{Read as _, Write as _},
        net::{SocketAddr, TcpListener, TcpStream},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };

    use super::*;

    fn args() -> crate::cli::ProxyArgs {
        crate::cli::ProxyArgs::default()
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect::<BTreeMap<_, _>>();
        move |name| map.get(name).cloned()
    }

    fn enabled(config: &ProxyConfig) -> &ProxySettings {
        match config {
            ProxyConfig::Enabled(settings) => settings.as_ref(),
            other => panic!("expected enabled proxy, got {other:?}"),
        }
    }

    fn environment_map(environment: &ProxyEnvironment) -> BTreeMap<String, String> {
        environment
            .variables
            .iter()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect()
    }

    fn removals(environment: &ProxyEnvironment) -> BTreeSet<String> {
        environment
            .removals
            .iter()
            .map(|key| key.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn precedence_is_cli_then_hapx_then_standard_then_unset() {
        let standard = env(&[
            ("http_proxy", "http://standard-http:8080"),
            ("https_proxy", "http://standard-https:8443"),
        ]);
        let unset = ProxyConfig::resolve(&args(), &|_| None).unwrap();
        assert_eq!(unset, ProxyConfig::Unset);

        let from_standard = ProxyConfig::resolve(&args(), &standard).unwrap();
        let settings = enabled(&from_standard);
        assert_eq!(settings.source, ProxySource::StandardEnvironment);
        assert_eq!(
            settings.http.as_ref().unwrap().sanitized_url(),
            "http://standard-http:8080"
        );
        assert_eq!(
            settings.https.as_ref().unwrap().sanitized_url(),
            "http://standard-https:8443"
        );

        let hapx = env(&[
            ("http_proxy", "http://standard-http:8080"),
            ("HAPX_PROXY", "http://hapx:3128"),
        ]);
        let from_hapx = ProxyConfig::resolve(&args(), &hapx).unwrap();
        let settings = enabled(&from_hapx);
        assert_eq!(settings.source, ProxySource::HapxEnvironment);
        assert_eq!(
            settings.http.as_ref().unwrap().sanitized_url(),
            "http://hapx:3128"
        );
        assert_eq!(
            settings.https.as_ref().unwrap().sanitized_url(),
            "http://hapx:3128"
        );

        let cli = crate::cli::ProxyArgs {
            proxy: Some("http://cli:8888".to_owned()),
            ..args()
        };
        let from_cli = ProxyConfig::resolve(&cli, &hapx).unwrap();
        assert_eq!(enabled(&from_cli).source, ProxySource::CommandLine);
        assert_eq!(
            enabled(&from_cli).http.as_ref().unwrap().sanitized_url(),
            "http://cli:8888"
        );
    }

    #[test]
    fn lower_case_wins_a_conflict_and_the_warning_has_no_values() {
        let config = ProxyConfig::resolve(
            &args(),
            &env(&[
                ("http_proxy", "http://lower:8080"),
                ("HTTP_PROXY", "http://upper:9090"),
            ]),
        )
        .unwrap();
        let settings = enabled(&config);
        assert_eq!(
            settings.http.as_ref().unwrap().sanitized_url(),
            "http://lower:8080"
        );
        let description = config.describe().join("\n");
        assert!(description.contains("ignoring HTTP_PROXY"), "{description}");
        assert!(!description.contains("upper:9090"));
    }

    #[test]
    fn equal_case_variants_do_not_warn() {
        let config = ProxyConfig::resolve(
            &args(),
            &env(&[
                ("http_proxy", "http://same:8080"),
                ("HTTP_PROXY", "http://same:8080"),
            ]),
        )
        .unwrap();
        assert!(enabled(&config).warnings.is_empty());
    }

    #[test]
    fn protocols_are_independent_and_all_proxy_is_a_fallback() {
        let only_http =
            ProxyConfig::resolve(&args(), &env(&[("http_proxy", "http://http-only:8080")]))
                .unwrap();
        let settings = enabled(&only_http);
        assert!(settings.http.is_some());
        assert!(settings.https.is_none());

        let all = ProxyConfig::resolve(&args(), &env(&[("all_proxy", "http://all:1080")])).unwrap();
        let settings = enabled(&all);
        assert_eq!(
            settings.http.as_ref().unwrap().sanitized_url(),
            "http://all:1080"
        );
        assert_eq!(
            settings.https.as_ref().unwrap().sanitized_url(),
            "http://all:1080"
        );

        let explicit = ProxyConfig::resolve(
            &args(),
            &env(&[
                ("https_proxy", "http://https:8443"),
                ("all_proxy", "http://all:1080"),
            ]),
        )
        .unwrap();
        let settings = enabled(&explicit);
        assert_eq!(
            settings.http.as_ref().unwrap().sanitized_url(),
            "http://all:1080"
        );
        assert_eq!(
            settings.https.as_ref().unwrap().sanitized_url(),
            "http://https:8443"
        );
    }

    #[test]
    fn cli_credentials_require_the_proxy_and_pair_each_other() {
        for cli in [
            crate::cli::ProxyArgs {
                proxy_user: Some("proxy-user".to_owned()),
                ..args()
            },
            crate::cli::ProxyArgs {
                proxy_password: Some("secret".to_owned()),
                ..args()
            },
            crate::cli::ProxyArgs {
                proxy_auth: Some(ProxyAuthChoice::Basic),
                ..args()
            },
            crate::cli::ProxyArgs {
                proxy_domain: Some("CORP".to_owned()),
                ..args()
            },
        ] {
            let error = ProxyConfig::resolve(&cli, &no_env).unwrap_err().to_string();
            assert!(error.contains("require --proxy"), "{error}");
        }

        let cli = crate::cli::ProxyArgs {
            proxy: Some("http://proxy:8080".to_owned()),
            proxy_user: Some("proxy-user".to_owned()),
            ..args()
        };
        let error = ProxyConfig::resolve(&cli, &no_env).unwrap_err().to_string();
        assert!(error.contains("requires a password"), "{error}");

        let cli = crate::cli::ProxyArgs {
            proxy: Some("http://proxy:8080".to_owned()),
            proxy_password: Some("secret".to_owned()),
            ..args()
        };
        let error = ProxyConfig::resolve(&cli, &no_env).unwrap_err().to_string();
        assert!(error.contains("requires a user name"), "{error}");
    }

    #[test]
    fn no_proxy_disables_every_managed_variable_and_rejects_mixed_flags() {
        let cli = crate::cli::ProxyArgs {
            no_proxy: true,
            proxy: Some("http://proxy:8080".to_owned()),
            ..args()
        };
        let error = ProxyConfig::resolve(&cli, &no_env).unwrap_err().to_string();
        assert!(error.contains("cannot be combined"), "{error}");

        let disabled = ProxyConfig::resolve(
            &crate::cli::ProxyArgs {
                no_proxy: true,
                ..args()
            },
            &env(&[("http_proxy", "http://inherited:8080")]),
        )
        .unwrap();
        assert_eq!(
            disabled,
            ProxyConfig::Disabled {
                source: ProxyDisableSource::CommandLine
            }
        );
        let environment = disabled.environment();
        assert!(environment.variables.is_empty());
        assert_eq!(
            removals(&environment),
            MANAGED_ENVIRONMENT
                .iter()
                .chain(HAPX_ENVIRONMENT)
                .map(|name| (*name).to_owned())
                .collect::<BTreeSet<_>>()
        );

        let hapx_disabled = ProxyConfig::resolve(
            &args(),
            &env(&[
                ("HAPX_NO_PROXY", "yes"),
                ("HAPX_PROXY", "http://proxy:8080"),
            ]),
        )
        .unwrap_err()
        .to_string();
        assert!(
            hapx_disabled.contains("cannot be combined"),
            "{hapx_disabled}"
        );

        let invalid = ProxyConfig::resolve(&args(), &env(&[("HAPX_NO_PROXY", "maybe")]))
            .unwrap_err()
            .to_string();
        assert!(invalid.contains("HAPX_NO_PROXY"), "{invalid}");
    }

    #[test]
    fn hapx_no_proxy_disables_inherited_standard_variables() {
        let config = ProxyConfig::resolve(
            &args(),
            &env(&[
                ("HAPX_NO_PROXY", "1"),
                ("http_proxy", "http://inherited:8080"),
                ("https_proxy", "http://inherited:8443"),
            ]),
        )
        .unwrap();
        assert_eq!(
            config,
            ProxyConfig::Disabled {
                source: ProxyDisableSource::HapxEnvironment
            }
        );
        let environment = config.environment();
        assert!(environment.variables.is_empty());
        let removed = removals(&environment);
        assert!(removed.contains("http_proxy"));
        assert!(removed.contains("HTTPS_PROXY"));
    }

    #[test]
    fn invalid_hapx_auth_and_domain_are_rejected() {
        let invalid_auth = ProxyConfig::resolve(
            &args(),
            &env(&[
                ("HAPX_PROXY", "http://proxy:8080"),
                ("HAPX_PROXY_AUTH", "digest"),
            ]),
        )
        .unwrap_err()
        .to_string();
        assert!(invalid_auth.contains("HAPX_PROXY_AUTH"), "{invalid_auth}");

        let domain_without_ntlm = ProxyConfig::resolve(
            &args(),
            &env(&[
                ("HAPX_PROXY", "http://proxy:8080"),
                ("HAPX_PROXY_DOMAIN", "CORP"),
            ]),
        )
        .unwrap_err()
        .to_string();
        assert!(
            domain_without_ntlm.contains("requires --proxy-auth ntlm"),
            "{domain_without_ntlm}"
        );
    }

    #[test]
    fn hapx_no_proxy_false_does_not_disable() {
        let config = ProxyConfig::resolve(
            &args(),
            &env(&[
                ("HAPX_NO_PROXY", "false"),
                ("HAPX_PROXY", "http://proxy:8080"),
            ]),
        )
        .unwrap();
        assert!(matches!(config, ProxyConfig::Enabled(_)));
    }

    #[test]
    fn invalid_proxy_urls_are_rejected_without_echoing_the_url() {
        let cases = [
            "",
            "proxy:8080",
            "https://proxy:8080",
            "http://proxy:8080/path",
            "http://proxy:8080?query=1",
            "http://proxy:8080#fragment",
            "http://",
            "http://proxy:0",
            "http://proxy:70000",
            "http://user@proxy:8080",
            "http://:password@proxy:8080",
            "http://user:password@proxy:8080/secret-path",
        ];
        for url in cases {
            let cli = crate::cli::ProxyArgs {
                proxy: Some(url.to_owned()),
                ..args()
            };
            let error = ProxyConfig::resolve(&cli, &no_env)
                .expect_err("invalid URL must be rejected")
                .to_string();
            assert!(!error.is_empty(), "{url}");
            assert!(!error.contains("password@proxy"), "{url}: {error}");
            assert!(!error.contains("secret-path"), "{url}: {error}");
        }
    }

    #[test]
    fn ipv6_hosts_and_default_ports_are_supported() {
        let cli = crate::cli::ProxyArgs {
            proxy: Some("http://[2001:db8::1]/".to_owned()),
            ..args()
        };
        let config = ProxyConfig::resolve(&cli, &no_env).unwrap();
        assert_eq!(
            enabled(&config).http.as_ref().unwrap().child_url(),
            "http://[2001:db8::1]:80"
        );

        let cli = crate::cli::ProxyArgs {
            proxy: Some("http://[::1]:8080".to_owned()),
            ..args()
        };
        let config = ProxyConfig::resolve(&cli, &no_env).unwrap();
        assert_eq!(
            enabled(&config).http.as_ref().unwrap().child_url(),
            "http://[::1]:8080"
        );
    }

    #[test]
    fn credentials_are_percent_encoded_once_and_never_printed() {
        let cli = crate::cli::ProxyArgs {
            proxy: Some("http://proxy.example:8080".to_owned()),
            proxy_user: Some("dom\\proxy-user".to_owned()),
            proxy_password: Some("p@ss:word/word".to_owned()),
            ..args()
        };
        let config = ProxyConfig::resolve(&cli, &no_env).unwrap();
        let endpoint = enabled(&config).http.as_ref().unwrap();
        let child_url = endpoint.child_url();
        assert_eq!(
            child_url,
            "http://dom%5Cproxy-user:p%40ss%3Aword%2Fword@proxy.example:8080"
        );

        let parsed = ProxyEndpoint::parse(&child_url, "round trip").unwrap();
        assert_eq!(parsed.auth, endpoint.auth);

        let debug = format!("{config:?}");
        let described = config.describe().join("\n");
        for text in [&debug, &described] {
            assert!(!text.contains("p@ss"), "{text}");
            assert!(!text.contains("p%40ss"), "{text}");
            assert!(!text.contains("dom\\proxy-user"), "{text}");
        }
        assert!(described.contains("basic auth"), "{described}");
    }

    #[test]
    fn invalid_credential_url_never_leaks_the_password() {
        let cli = crate::cli::ProxyArgs {
            proxy: Some("http://proxy-user:sample-secret@proxy.example:99999".to_owned()),
            ..args()
        };
        let error = ProxyConfig::resolve(&cli, &no_env).unwrap_err().to_string();
        assert!(!error.contains("sample-secret"), "{error}");
        assert!(!error.contains("proxy-user"), "{error}");
    }

    #[test]
    fn url_userinfo_and_explicit_credentials_are_mutually_exclusive() {
        let cli = crate::cli::ProxyArgs {
            proxy: Some("http://url-user:url-pass@proxy:8080".to_owned()),
            proxy_user: Some("flag-user".to_owned()),
            proxy_password: Some("flag-pass".to_owned()),
            ..args()
        };
        let error = ProxyConfig::resolve(&cli, &no_env).unwrap_err().to_string();
        assert!(error.contains("already contains credentials"), "{error}");
    }

    #[test]
    fn basic_auth_accepts_url_userinfo_but_ntlm_does_not() {
        let cli = crate::cli::ProxyArgs {
            proxy: Some("http://url-user:url-pass@proxy:8080".to_owned()),
            proxy_auth: Some(ProxyAuthChoice::Basic),
            ..args()
        };
        let config = ProxyConfig::resolve(&cli, &no_env).unwrap();
        assert_eq!(
            enabled(&config).http.as_ref().unwrap().child_url(),
            "http://url-user:url-pass@proxy:8080"
        );

        let cli = crate::cli::ProxyArgs {
            proxy: Some("http://url-user:url-pass@proxy:8080".to_owned()),
            proxy_auth: Some(ProxyAuthChoice::Ntlm),
            ..args()
        };
        let error = ProxyConfig::resolve(&cli, &no_env).unwrap_err().to_string();
        assert!(error.contains("Basic userinfo"), "{error}");
        assert!(!error.contains("url-pass"), "{error}");
    }

    #[test]
    fn basic_requires_credentials_and_domain_requires_ntlm() {
        let basic_without_credentials = crate::cli::ProxyArgs {
            proxy: Some("http://proxy:8080".to_owned()),
            proxy_auth: Some(ProxyAuthChoice::Basic),
            ..args()
        };
        assert!(
            ProxyConfig::resolve(&basic_without_credentials, &no_env)
                .unwrap_err()
                .to_string()
                .contains("requires a user name")
        );

        let basic_with_domain = crate::cli::ProxyArgs {
            proxy: Some("http://proxy:8080".to_owned()),
            proxy_auth: Some(ProxyAuthChoice::Basic),
            proxy_user: Some("proxy-user".to_owned()),
            proxy_password: Some("secret".to_owned()),
            proxy_domain: Some("CORP".to_owned()),
            ..args()
        };
        assert!(
            ProxyConfig::resolve(&basic_with_domain, &no_env)
                .unwrap_err()
                .to_string()
                .contains("requires --proxy-auth ntlm")
        );
    }

    #[test]
    fn ntlm_activation_routes_tools_to_the_authenticated_loopback_forwarder() {
        let cli = crate::cli::ProxyArgs {
            proxy: Some("http://proxy:8080".to_owned()),
            proxy_auth: Some(ProxyAuthChoice::Ntlm),
            proxy_user: Some("proxy-user".to_owned()),
            proxy_password: Some("secret".to_owned()),
            proxy_domain: Some("CORP.EXAMPLE".to_owned()),
            ..args()
        };
        let plan = ProxyConfig::resolve(&cli, &no_env)
            .unwrap()
            .activate()
            .unwrap();
        assert!(plan.uses_ntlm_forwarder());
        let environment = environment_map(&plan.environment());
        let url = environment.get("HTTP_PROXY").expect("a routed endpoint");
        assert!(url.starts_with("http://hapx:"), "{url}");
        assert!(url.contains("@127.0.0.1:"), "{url}");
        assert_eq!(environment.get("HTTPS_PROXY"), Some(url));
        assert!(!url.contains("proxy-user"), "{url}");
        assert!(!url.contains("secret"), "{url}");
        // The temporary password is the only credential in the child URL and
        // it is not the enterprise password.
        let password = url
            .strip_prefix("http://hapx:")
            .and_then(|rest| rest.split_once('@'))
            .map(|(password, _)| password)
            .expect("a temporary password");
        assert_eq!(password.len(), 64, "{url}");
        assert!(
            password
                .chars()
                .all(|character| character.is_ascii_hexdigit())
        );
        let described = plan.describe().join("\n");
        assert!(described.contains("ntlm auth"), "{described}");
        assert!(described.contains("NTLM forwarder"), "{described}");
        assert!(!described.contains("proxy-user"), "{described}");
        assert!(!described.contains("secret"), "{described}");
        assert!(!described.contains(password), "{described}");
        assert!(!format!("{plan:?}").contains("secret"));
        assert!(!format!("{plan:?}").contains(password));

        let invalid_domain = crate::cli::ProxyArgs {
            proxy: Some("http://proxy:8080".to_owned()),
            proxy_auth: Some(ProxyAuthChoice::Ntlm),
            proxy_user: Some("proxy-user".to_owned()),
            proxy_password: Some("secret".to_owned()),
            proxy_domain: Some("CORP\\EXAMPLE".to_owned()),
            ..args()
        };
        assert!(
            ProxyConfig::resolve(&invalid_domain, &no_env)
                .unwrap_err()
                .to_string()
                .contains("may contain only")
        );
    }

    #[test]
    fn hapx_environment_credentials_are_supported() {
        let config = ProxyConfig::resolve(
            &args(),
            &env(&[
                ("HAPX_PROXY", "http://proxy:8080"),
                ("HAPX_PROXY_USER", "proxy-user"),
                ("HAPX_PROXY_PASSWORD", "secret"),
                ("HAPX_PROXY_AUTH", "BASIC"),
            ]),
        )
        .unwrap();
        assert_eq!(
            enabled(&config).http.as_ref().unwrap().child_url(),
            "http://proxy-user:secret@proxy:8080"
        );

        let missing_url = ProxyConfig::resolve(
            &args(),
            &env(&[
                ("HAPX_PROXY_USER", "proxy-user"),
                ("HAPX_PROXY_PASSWORD", "secret"),
            ]),
        )
        .unwrap_err()
        .to_string();
        assert!(missing_url.contains("require HAPX_PROXY"), "{missing_url}");
    }

    #[test]
    fn environment_sets_both_cases_npm_variables_and_node_opt_in() {
        let config = ProxyConfig::resolve(
            &args(),
            &env(&[
                ("http_proxy", "http://http:8080"),
                ("https_proxy", "http://https:8443"),
                ("no_proxy", ".example.com,localhost:9000"),
            ]),
        )
        .unwrap();
        let map = environment_map(&config.environment());
        assert_eq!(map.get("http_proxy").unwrap(), "http://http:8080");
        assert_eq!(map.get("HTTP_PROXY").unwrap(), "http://http:8080");
        assert_eq!(map.get("https_proxy").unwrap(), "http://https:8443");
        assert_eq!(map.get("HTTPS_PROXY").unwrap(), "http://https:8443");
        assert_eq!(map.get("no_proxy").unwrap(), ".example.com,localhost:9000");
        assert_eq!(map.get("NO_PROXY").unwrap(), ".example.com,localhost:9000");
        assert_eq!(map.get("npm_config_proxy").unwrap(), "http://http:8080");
        assert_eq!(
            map.get("npm_config_https_proxy").unwrap(),
            "http://https:8443"
        );
        assert_eq!(map.get("NODE_USE_ENV_PROXY").unwrap(), "1");
        assert!(!map.contains_key("all_proxy"));
    }

    #[test]
    fn unset_proxy_leaves_standard_variables_alone_but_removes_hapx_inputs() {
        let environment = ProxyConfig::Unset.environment();
        assert!(environment.variables.is_empty());
        assert_eq!(
            removals(&environment),
            HAPX_ENVIRONMENT
                .iter()
                .map(|name| (*name).to_owned())
                .collect()
        );
    }

    #[test]
    fn hapx_proxy_inputs_never_reach_a_child_environment() {
        for env_pairs in [
            vec![
                ("HAPX_PROXY", "http://proxy.example:8080"),
                ("HAPX_PROXY_AUTH", "ntlm"),
                ("HAPX_PROXY_USER", "proxy-user"),
                ("HAPX_PROXY_PASSWORD", "sample-secret"),
                ("HAPX_PROXY_DOMAIN", "CORP"),
            ],
            vec![(
                "HAPX_PROXY",
                "http://proxy-user:sample-pass@proxy.example:8080",
            )],
            vec![
                ("HAPX_PROXY", "http://proxy.example:8080"),
                ("HAPX_PROXY_USER", "proxy-user"),
                ("HAPX_PROXY_PASSWORD", "sample-secret"),
            ],
        ] {
            let config = ProxyConfig::resolve(&args(), &env(&env_pairs)).unwrap();
            let plan = config.activate().unwrap();
            let environment = plan.environment();
            let removed = removals(&environment);
            let variables = environment_map(&environment);
            for name in HAPX_ENVIRONMENT {
                assert!(removed.contains(*name), "{name} must be removed");
                assert!(!variables.contains_key(*name), "{name} must not be set");
            }
            for key in variables.keys() {
                assert!(
                    !key.starts_with("HAPX_"),
                    "{key} must not be a child variable"
                );
            }
            if env_pairs.iter().any(|(_, value)| value.contains("ntlm")) {
                let url = variables.get("HTTP_PROXY").expect("a routed endpoint");
                assert!(url.starts_with("http://hapx:"), "{url}");
                assert!(url.contains("@127.0.0.1:"), "{url}");
                assert!(!url.contains("proxy-user"), "{url}");
                assert!(!url.contains("sample-secret"), "{url}");
            }

            let mut spec = CommandSpec::new("tool");
            plan.apply_to(&mut spec);
            for name in HAPX_ENVIRONMENT {
                assert!(
                    spec.env_remove.iter().any(|key| key == name),
                    "{name} must be removed from the child command"
                );
                assert!(
                    !spec.env.iter().any(|(key, _)| key == name),
                    "{name} must not be assigned to the child command"
                );
            }
        }
    }

    #[test]
    fn emulator_requires_one_endpoint() {
        let differing = ProxyConfig::resolve(
            &args(),
            &env(&[
                ("http_proxy", "http://http:8080"),
                ("https_proxy", "http://https:8443"),
            ]),
        )
        .unwrap();
        assert!(differing.emulator_proxy().is_err());

        let same =
            ProxyConfig::resolve(&args(), &env(&[("HAPX_PROXY", "http://proxy:8080")])).unwrap();
        assert_eq!(
            same.emulator_proxy().unwrap().as_deref(),
            Some("http://proxy:8080")
        );

        assert_eq!(ProxyConfig::Unset.emulator_proxy().unwrap(), None);
    }

    #[test]
    fn bypass_rules_cover_domains_ports_ips_ipv6_and_cidr() {
        let list = BypassList::parse(
            "example.com,.corp.example,localhost:9000,10.1.2.3,[::1]:8443,192.168.0.0/16,2001:db8::/32",
        )
        .unwrap();
        assert!(list.matches("example.com", 443));
        assert!(list.matches("sub.example.com", 443));
        assert!(list.matches("corp.example", 443));
        assert!(
            BypassList::parse("*.wild.example")
                .unwrap()
                .matches("a.wild.example", 80)
        );
        assert!(list.matches("localhost", 9000));
        assert!(!list.matches("localhost", 9001));
        assert!(list.matches("10.1.2.3", 443));
        assert!(list.matches("::1", 8443));
        assert!(!list.matches("::1", 8444));
        assert!(list.matches("192.168.44.55", 443));
        assert!(list.matches("2001:db8::5", 443));
        assert!(!list.matches("10.0.0.1", 443));
        assert!(
            BypassList::parse("*")
                .unwrap()
                .matches("anything.invalid", 1)
        );

        let without_star = BypassList::parse("example.com").unwrap();
        assert!(without_star.matches("example.com", 80));
        assert!(without_star.matches("www.example.com", 80));
        assert!(!without_star.matches("notexample.com", 80));

        // The exported spelling is what the external tools match. A leading dot
        // must survive: ohpm 26.0.0.630 only suffix-matches the dotted form, so
        // exporting `.corp.example` as `corp.example` would stop bypassing
        // `build.corp.example`.
        assert_eq!(
            list.as_env_value().unwrap(),
            "example.com,.corp.example,localhost:9000,10.1.2.3,[::1]:8443,192.168.0.0/16,2001:db8::/32"
        );
        assert_eq!(
            BypassList::parse("*.wild.example")
                .unwrap()
                .as_env_value()
                .as_deref(),
            Some(".wild.example")
        );
        assert_eq!(
            BypassList::parse("example.com")
                .unwrap()
                .as_env_value()
                .as_deref(),
            Some("example.com")
        );
    }

    #[test]
    fn invalid_bypass_entries_are_errors() {
        for value in [
            "http://proxy.example",
            "[::1",
            "10.0.0.0/33",
            "example.com:0",
            "example.com:notaport",
            "::1/129",
        ] {
            assert!(BypassList::parse(value).is_err(), "{value}");
        }
    }

    #[test]
    fn a_malformed_bypass_list_only_matters_when_a_proxy_is_configured() {
        let unset =
            ProxyConfig::resolve(&args(), &env(&[("no_proxy", "http://not-a-bypass-entry")]))
                .unwrap();
        assert_eq!(unset, ProxyConfig::Unset);

        let configured = ProxyConfig::resolve(
            &args(),
            &env(&[
                ("http_proxy", "http://proxy:8080"),
                ("no_proxy", "http://not-a-bypass-entry"),
            ]),
        )
        .unwrap_err()
        .to_string();
        assert!(configured.contains("no_proxy entry"), "{configured}");
    }

    #[test]
    fn no_proxy_case_conflict_prefers_lowercase() {
        let config = ProxyConfig::resolve(
            &args(),
            &env(&[
                ("HAPX_PROXY", "http://proxy:8080"),
                ("no_proxy", "lower.example"),
                ("NO_PROXY", "upper.example"),
            ]),
        )
        .unwrap();
        let description = config.describe().join("\n");
        assert!(
            description.contains("proxy bypass: lower.example"),
            "{description}"
        );
        assert!(description.contains("ignoring NO_PROXY"), "{description}");
        assert!(!description.contains("upper.example"));
    }

    // -- A loopback proxy that actually speaks HTTP and CONNECT -------------

    fn base64(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut encoded = String::new();
        for chunk in bytes.chunks(3) {
            let value = (u32::from(chunk[0]) << 16)
                | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
                | u32::from(*chunk.get(2).unwrap_or(&0));
            encoded.push(char::from(TABLE[((value >> 18) & 0x3f) as usize]));
            encoded.push(char::from(TABLE[((value >> 12) & 0x3f) as usize]));
            encoded.push(if chunk.len() > 1 {
                char::from(TABLE[((value >> 6) & 0x3f) as usize])
            } else {
                '='
            });
            encoded.push(if chunk.len() > 2 {
                char::from(TABLE[(value & 0x3f) as usize])
            } else {
                '='
            });
        }
        encoded
    }

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), expected);
        }
    }

    struct EchoTarget {
        address: SocketAddr,
        hits: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl EchoTarget {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_hits = Arc::clone(&hits);
            let thread_stop = Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !thread_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            thread_hits.fetch_add(1, Ordering::SeqCst);
                            stream.set_nonblocking(false).unwrap();
                            stream
                                .set_read_timeout(Some(Duration::from_secs(2)))
                                .unwrap();
                            let mut buffer = [0u8; 4];
                            if stream.read_exact(&mut buffer).is_ok() {
                                let _ = stream.write_all(b"pong");
                            }
                            return;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => return,
                    }
                }
            });
            Self {
                address,
                hits,
                stop,
                thread: Some(thread),
            }
        }

        fn address(&self) -> SocketAddr {
            self.address
        }

        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }
    }

    impl Drop for EchoTarget {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ProxyMode {
        Http,
        Connect,
    }

    type RecordedRequest = (String, String, Option<String>);

    struct TestProxy {
        address: SocketAddr,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        target_hits: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl TestProxy {
        fn start(expected: Option<&str>, mode: ProxyMode, target: Option<SocketAddr>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let target_hits = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let expected = expected.map(str::to_owned);
            let thread_requests = Arc::clone(&requests);
            let thread_hits = Arc::clone(&target_hits);
            let thread_stop = Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !thread_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                    let (mut stream, _) = match listener.accept() {
                        Ok(connection) => connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(_) => return,
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                            Err(_) => break,
                        }
                        if buffer.len() > 64 * 1024 {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&buffer).into_owned();
                    let mut lines = text.lines();
                    let request_line = lines.next().unwrap_or_default().to_owned();
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_owned();
                    let target_text = parts.next().unwrap_or_default().to_owned();
                    let auth = text.lines().find_map(|line| {
                        line.split_once(':').and_then(|(name, value)| {
                            name.eq_ignore_ascii_case("proxy-authorization")
                                .then(|| value.trim().to_owned())
                        })
                    });
                    thread_requests.lock().unwrap().push((
                        method.clone(),
                        target_text.clone(),
                        auth.clone(),
                    ));
                    if let Some(expected) = &expected
                        && auth.as_deref() != Some(expected.as_str())
                    {
                        let response = b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"test\"\r\nContent-Length: 0\r\n\r\n";
                        let _ = stream.write_all(response);
                        continue;
                    }
                    match mode {
                        ProxyMode::Http => {
                            let body = b"proxied";
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.write_all(body);
                        }
                        ProxyMode::Connect => {
                            let Some(target) = target else {
                                continue;
                            };
                            let Ok(mut upstream) = TcpStream::connect(target) else {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n",
                                );
                                continue;
                            };
                            thread_hits.fetch_add(1, Ordering::SeqCst);
                            let _ =
                                stream.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
                            stream
                                .set_read_timeout(Some(Duration::from_secs(2)))
                                .unwrap();
                            let mut client_buffer = [0u8; 4];
                            if stream.read_exact(&mut client_buffer).is_ok() {
                                let _ = upstream.write_all(&client_buffer);
                                let mut upstream_buffer = [0u8; 4];
                                if upstream.read_exact(&mut upstream_buffer).is_ok() {
                                    let _ = stream.write_all(&upstream_buffer);
                                }
                            }
                        }
                    }
                }
            });
            Self {
                address,
                requests,
                target_hits,
                stop,
                thread: Some(thread),
            }
        }

        fn url(&self, user: Option<(&str, &str)>) -> String {
            match user {
                Some((user, password)) => format!(
                    "http://{}:{}@{}",
                    percent_encode(user),
                    percent_encode(password),
                    self.address
                ),
                None => format!("http://{}", self.address),
            }
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.requests.lock().unwrap().clone()
        }

        fn target_hits(&self) -> usize {
            self.target_hits.load(Ordering::SeqCst)
        }
    }

    impl Drop for TestProxy {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn connect_and_request(proxy: &str, request: &str) -> std::io::Result<(String, Vec<u8>)> {
        let url = Url::parse(proxy).unwrap();
        let address = format!(
            "{}:{}",
            url.host_str().unwrap(),
            url.port_or_known_default().unwrap()
        );
        let mut stream = TcpStream::connect(address)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.write_all(request.as_bytes())?;
        let mut response = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    response.extend_from_slice(&chunk[..read]);
                    // Stop only when the declared body is complete: breaking at
                    // the header terminator makes the assertion on the body
                    // depend on whether both writes happened to share a TCP
                    // segment, which is flaky under parallel test load.
                    if response_is_complete(&response) {
                        break;
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok((String::from_utf8_lossy(&response).into_owned(), response))
    }

    fn response_is_complete(response: &[u8]) -> bool {
        let Some(header_end) = response.windows(4).position(|window| window == b"\r\n\r\n") else {
            return false;
        };
        let headers = String::from_utf8_lossy(&response[..header_end]);
        let length = headers.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        });
        length.is_none_or(|length| response.len() >= header_end + 4 + length)
    }

    fn authorization_for(proxy: &str) -> String {
        let url = Url::parse(proxy).unwrap();
        let user = percent_decode(url.username()).unwrap();
        let password = percent_decode(url.password().unwrap_or_default()).unwrap();
        format!("Basic {}", base64(format!("{user}:{password}").as_bytes()))
    }

    fn proxy_config(proxy_url: &str) -> ProxyConfig {
        ProxyConfig::resolve(
            &crate::cli::ProxyArgs {
                proxy: Some(proxy_url.to_owned()),
                ..args()
            },
            &no_env,
        )
        .unwrap()
    }

    #[test]
    fn basic_http_request_really_travels_through_the_proxy() {
        let expected = format!("Basic {}", base64(b"proxy-user:sample-secret"));
        let proxy = TestProxy::start(Some(&expected), ProxyMode::Http, None);
        let config = proxy_config(&proxy.url(Some(("proxy-user", "sample-secret"))));
        let environment = environment_map(&config.environment());
        let proxy_url = environment.get("HTTP_PROXY").unwrap();
        assert_eq!(
            authorization_for(proxy_url),
            expected,
            "the plan's URL must decode to the configured credentials"
        );

        let request = format!(
            "GET http://target.example/resource HTTP/1.1\r\nHost: target.example\r\nProxy-Authorization: {}\r\nConnection: close\r\n\r\n",
            authorization_for(proxy_url)
        );
        let (response, _) = connect_and_request(proxy_url, &request).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("proxied"));

        let requests = proxy.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "GET");
        assert_eq!(requests[0].1, "http://target.example/resource");
        assert_eq!(requests[0].2.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn basic_https_connect_really_reaches_the_target_through_the_proxy() {
        let target = EchoTarget::start();
        let expected = format!("Basic {}", base64(b"proxy-user:sample-secret"));
        let proxy = TestProxy::start(Some(&expected), ProxyMode::Connect, Some(target.address()));
        let config = proxy_config(&proxy.url(Some(("proxy-user", "sample-secret"))));
        let environment = environment_map(&config.environment());
        let proxy_url = environment.get("HTTPS_PROXY").unwrap();

        let request = format!(
            "CONNECT {} HTTP/1.1\r\nHost: {}\r\nProxy-Authorization: {}\r\n\r\n",
            target.address(),
            target.address(),
            authorization_for(proxy_url)
        );
        let url = Url::parse(proxy_url).unwrap();
        let address = format!(
            "{}:{}",
            url.host_str().unwrap(),
            url.port_or_known_default().unwrap()
        );
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = Vec::new();
        let mut chunk = [0u8; 256];
        while !response.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = stream.read(&mut chunk).unwrap();
            if read == 0 {
                break;
            }
            response.extend_from_slice(&chunk[..read]);
        }
        assert!(
            String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200"),
            "{}",
            String::from_utf8_lossy(&response)
        );
        stream.write_all(b"ping").unwrap();
        let mut echoed = [0u8; 4];
        stream.read_exact(&mut echoed).unwrap();
        assert_eq!(&echoed, b"pong");
        assert_eq!(target.hits(), 1);
        assert_eq!(proxy.target_hits(), 1);
        assert_eq!(proxy.requests()[0].0, "CONNECT");
        assert_eq!(proxy.requests()[0].1, target.address().to_string());
    }

    #[test]
    fn a_wrong_password_gets_407_and_never_dials_the_target() {
        let target = EchoTarget::start();
        let expected = format!("Basic {}", base64(b"proxy-user:sample-secret"));
        let proxy = TestProxy::start(Some(&expected), ProxyMode::Connect, Some(target.address()));
        let config = proxy_config(&proxy.url(Some(("proxy-user", "wrong"))));
        let environment = environment_map(&config.environment());
        let proxy_url = environment.get("HTTPS_PROXY").unwrap();
        let request = format!(
            "CONNECT {} HTTP/1.1\r\nHost: {}\r\nProxy-Authorization: {}\r\n\r\n",
            target.address(),
            target.address(),
            authorization_for(proxy_url)
        );
        let url = Url::parse(proxy_url).unwrap();
        let address = format!(
            "{}:{}",
            url.host_str().unwrap(),
            url.port_or_known_default().unwrap()
        );
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = [0u8; 512];
        let read = stream.read(&mut response).unwrap();
        let response = String::from_utf8_lossy(&response[..read]);
        assert!(response.starts_with("HTTP/1.1 407"), "{response}");
        assert!(response.contains("Proxy-Authenticate: Basic"));

        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            target.hits(),
            0,
            "a failed proxy auth must not fall back to a direct connection"
        );
        assert_eq!(proxy.target_hits(), 0);
    }

    #[test]
    fn a_407_challenge_is_answered_with_basic_and_succeeds() {
        let expected = format!("Basic {}", base64(b"proxy-user:sample-secret"));
        let proxy = TestProxy::start(Some(&expected), ProxyMode::Http, None);
        let config = proxy_config(&proxy.url(Some(("proxy-user", "sample-secret"))));
        let environment = environment_map(&config.environment());
        let proxy_url = environment.get("HTTP_PROXY").unwrap();
        let url = Url::parse(proxy_url).unwrap();
        let address = format!(
            "{}:{}",
            url.host_str().unwrap(),
            url.port_or_known_default().unwrap()
        );

        // First request without credentials: a proxy that requires Basic
        // answers 407 with a challenge instead of silently allowing traffic.
        let mut stream = TcpStream::connect(&address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .write_all(
                b"GET http://target.example/ HTTP/1.1\r\nHost: target.example\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        let mut response = [0u8; 512];
        let read = stream.read(&mut response).unwrap();
        assert!(String::from_utf8_lossy(&response[..read]).starts_with("HTTP/1.1 407"));

        // Retry on a new connection with the credentials the plan carries.
        let request = format!(
            "GET http://target.example/ HTTP/1.1\r\nHost: target.example\r\nProxy-Authorization: {}\r\nConnection: close\r\n\r\n",
            authorization_for(proxy_url)
        );
        let (response, _) = connect_and_request(proxy_url, &request).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert_eq!(proxy.requests().len(), 2);
        assert_eq!(proxy.requests()[0].2, None);
        assert_eq!(proxy.requests()[1].2.as_deref(), Some(expected.as_str()));
    }
}
