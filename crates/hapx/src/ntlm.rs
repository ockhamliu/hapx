// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! NTLMv2 proxy authentication and the loopback forwarder that carries it.
//!
//! # Why a forwarder
//!
//! NTLM is not a credential in a URL: it is a connection-oriented
//! challenge-response handshake, and none of the tools hapx starts (Node,
//! ohpm, the emulator) implements it. hapx therefore performs the handshake
//! itself and gives the tool an ordinary Basic-authenticated loopback proxy.
//! The tool sees `http://hapx:<temporary>@127.0.0.1:<port>`; the upstream proxy
//! sees NTLM messages.
//!
//! The loopback password is generated per forwarder from the operating system
//! CSPRNG and lives only as long as the [`NtlmForwarder`]. It proves that the
//! caller holds the credential hapx handed to the tool; it does not prove that
//! the caller is a hapx child, and it cannot isolate processes running as the
//! same user. The real enterprise password never reaches a child process.
//!
//! # Protocol scope
//!
//! NTLMv2 only (MS-NLMP 3.1.5.1.2) through the published `sspi` crate. The
//! crate owns the NTLM message encoding, the MD4/HMAC primitives, the random
//! client challenge and the MIC; hapx only adapts the state machine to HTTP
//! proxy authentication. A challenge without target information would require
//! NTLMv1; that is refused, never downgraded to. The MIC protects the NTLM
//! handshake messages themselves; it is not TLS channel binding (CBT), which
//! only applies to a TLS connection to the proxy and is out of scope here.
//!
//! # Forwarder contract
//!
//! * Listen on `127.0.0.1` only, with an ephemeral port chosen by the OS.
//! * Require `Proxy-Authorization: Basic ...` on every downstream request,
//!   before any DNS lookup, upstream connection or direct dial. Missing,
//!   malformed, duplicate, stale or wrong credentials get `407` with
//!   `Proxy-Authenticate: Basic realm="hapx-session"` and no side effect.
//! * Plain HTTP requests are decoded and re-encoded by hyper's HTTP/1
//!   server/client framing, so keep-alive, chunked bodies and hop-by-hop
//!   headers follow RFC 9112 instead of a raw TCP relay. The local
//!   `Proxy-Authorization` is stripped from every forwarded request.
//! * CONNECT is authenticated before the tunnel exists; after the `200`
//!   response the bytes are relayed without interpreting them as HTTP.
//! * One upstream TCP connection per downstream connection. NTLM binds the
//!   authentication to the connection, so the first request on a new upstream
//!   connection performs the handshake and later requests reuse it; a new
//!   connection performs a new handshake.
//! * `no_proxy` hosts are dialled directly, and only after local
//!   authentication succeeded.
//! * Authentication failure reaches the tool as an explicit `502`; the
//!   forwarder never retries directly and never switches to Basic.
//! * Credentials live only in this process's memory. Dropping the forwarder
//!   stops the listener and any in-flight sockets close with the runtime.

use std::{
    convert::Infallible,
    fmt,
    net::SocketAddr,
    sync::Arc,
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use http_body_util::{BodyExt as _, Full, Limited, combinators::BoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::Incoming,
    header::{
        CONNECTION, CONTENT_LENGTH, HOST, HeaderMap, HeaderValue, PROXY_AUTHENTICATE,
        PROXY_AUTHORIZATION, TE, TRAILER, TRANSFER_ENCODING, UPGRADE,
    },
    server::conn::http1,
    service::service_fn,
    upgrade::OnUpgrade,
};
use hyper_util::rt::TokioIo;
use subtle::ConstantTimeEq as _;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Mutex, oneshot},
    task::LocalSet,
    time::timeout,
};
use zeroize::{Zeroize, Zeroizing};

use crate::proxy::BypassList;

/// `proxy-connection` is de facto, not in the `http` header table.
const PROXY_CONNECTION: hyper::header::HeaderName =
    hyper::header::HeaderName::from_static("proxy-connection");
const KEEP_ALIVE: hyper::header::HeaderName = hyper::header::HeaderName::from_static("keep-alive");

const LOCAL_PROXY_USER: &str = "hapx";
const PASSWORD_BYTES: usize = 32;
const MAX_AUTH_HEADER_BYTES: usize = 4096;
const MAX_ENCODED_CREDENTIALS: usize = 2048;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_DISCARD_BYTES: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(300);

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type ProxyBody = BoxBody<Bytes, BoxError>;

/// The NTLM credentials hapx authenticates with.
///
/// `Debug` is redacted: no component may reach a log, an error or `--verbose`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct NtlmCredentials {
    pub(crate) user: String,
    pub(crate) password: String,
    pub(crate) domain: Option<String>,
}

impl NtlmCredentials {
    /// The `(domain, user)` pair the NTLMv2 hash uses.
    ///
    /// An explicit `--proxy-domain` wins. Otherwise `DOMAIN\user` written in
    /// the user name is split, because a backslash is not part of a SAM
    /// account name; a plain user goes to the empty domain (local account).
    fn domain_and_user(&self) -> (String, String) {
        if let Some(domain) = &self.domain {
            return (domain.clone(), self.user.clone());
        }
        match self.user.split_once('\\') {
            Some((domain, user)) if !domain.is_empty() && !user.is_empty() => {
                (domain.to_owned(), user.to_owned())
            }
            _ => (String::new(), self.user.clone()),
        }
    }
}

impl fmt::Debug for NtlmCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("NtlmCredentials(<redacted>)")
    }
}

impl Drop for NtlmCredentials {
    fn drop(&mut self) {
        self.user.zeroize();
        self.password.zeroize();
        if let Some(domain) = &mut self.domain {
            domain.zeroize();
        }
    }
}

// -- Narrow sspi adapter ----------------------------------------------------

/// One NTLM handshake on one upstream connection.
///
/// `sspi` owns the protocol; this type only translates between its security
/// buffers and the `Proxy-Authorization: NTLM <base64>` tokens. A session is
/// never reused across connections: NTLM authentication is bound to the
/// connection that performed it.
struct NtlmSession {
    ntlm: sspi::Ntlm,
    handle: Option<sspi::AuthIdentityBuffers>,
    target_name: String,
}

impl NtlmSession {
    fn new(credentials: &NtlmCredentials, target_name: &str) -> Result<Self> {
        let (domain, user) = credentials.domain_and_user();
        let username = sspi::Username::new(&user, (!domain.is_empty()).then_some(domain.as_str()))
            .map_err(|error| anyhow!("the NTLM user name is not valid: {error}"))?;
        let identity = sspi::AuthIdentity {
            username,
            password: credentials.password.clone().into(),
        };
        let mut ntlm = sspi::Ntlm::new();
        use sspi::Sspi as _;
        let acquired = ntlm
            .acquire_credentials_handle()
            .with_credential_use(sspi::CredentialUse::Outbound)
            .with_auth_data(&identity)
            .execute(&mut ntlm)
            .context("the NTLM credential handle could not be created")?;
        Ok(Self {
            ntlm,
            handle: acquired.credentials_handle,
            target_name: target_name.to_owned(),
        })
    }

    /// The Type 1 message, base64-encoded, for a bare `NTLM` challenge.
    fn negotiate(&mut self) -> Result<String> {
        self.step(None)
    }

    /// The Type 3 message for a Type 2 challenge, base64-encoded.
    fn authenticate(&mut self, challenge: &[u8]) -> Result<String> {
        validate_challenge(challenge)?;
        self.step(Some(challenge))
    }

    fn step(&mut self, challenge: Option<&[u8]>) -> Result<String> {
        let mut output = vec![sspi::SecurityBuffer::new(
            Vec::new(),
            sspi::BufferType::Token,
        )];
        let mut input;
        use sspi::Sspi as _;
        let mut builder = self
            .ntlm
            .initialize_security_context()
            .with_credentials_handle(&mut self.handle)
            .with_context_requirements(sspi::ClientRequestFlags::ALLOCATE_MEMORY)
            .with_target_data_representation(sspi::DataRepresentation::Native)
            .with_target_name(self.target_name.as_str())
            .with_output(&mut output);
        if let Some(challenge) = challenge {
            input = vec![sspi::SecurityBuffer::new(
                challenge.to_vec(),
                sspi::BufferType::Token,
            )];
            builder = builder.with_input(&mut input);
        }
        sspi::SspiImpl::initialize_security_context_impl(&mut self.ntlm, &mut builder)
            .context("the NTLM security context could not be advanced")?
            .resolve_to_result()
            .context("the NTLM handshake failed")?;
        Ok(BASE64.encode(&output[0].buffer))
    }
}

/// Refuse a challenge hapx cannot answer with NTLMv2.
///
/// A Type 2 message without target information would force NTLMv1; hapx never
/// downgrades, and `sspi` would otherwise decide that on its own. This is a
/// structural check only, not a second protocol implementation.
fn validate_challenge(challenge: &[u8]) -> Result<()> {
    if challenge.len() < 48 || challenge.len() > MAX_ENCODED_CREDENTIALS {
        bail!("the upstream proxy sent a malformed NTLM challenge");
    }
    if &challenge[..8] != b"NTLMSSP\0" {
        bail!("the upstream proxy sent a malformed NTLM challenge");
    }
    let message_type = u32::from_le_bytes(challenge[8..12].try_into().expect("four bytes"));
    if message_type != 2 {
        bail!("the upstream proxy did not send an NTLM challenge");
    }
    let target_info_length = usize::from(u16::from_le_bytes([challenge[40], challenge[41]]));
    if target_info_length == 0 {
        bail!(
            "the upstream proxy sent an NTLM challenge without target information, which \
             requires NTLMv1; hapx refuses to downgrade"
        );
    }
    Ok(())
}

// -- Loopback forwarder -----------------------------------------------------

/// The upstream proxy hapx authenticates against.
#[derive(Clone, Debug)]
pub(crate) struct UpstreamProxy {
    authority: String,
}

impl UpstreamProxy {
    pub(crate) fn new(authority: String) -> Self {
        Self { authority }
    }

    fn authority(&self) -> &str {
        &self.authority
    }

    /// The proxy host without its port, for the HTTP service name.
    fn host(&self) -> String {
        self.authority
            .parse::<hyper::http::uri::Authority>()
            .map(|authority| authority.host().to_owned())
            .unwrap_or_else(|_| self.authority.clone())
    }
}

/// A running loopback forwarder. Dropping it stops accepting connections.
pub(crate) struct NtlmForwarder {
    address: SocketAddr,
    password: Arc<Zeroizing<String>>,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl NtlmForwarder {
    /// Start a forwarder for one upstream endpoint.
    pub(crate) fn start(
        upstream: UpstreamProxy,
        credentials: NtlmCredentials,
        bypass: BypassList,
    ) -> Result<Self> {
        Self::start_at("127.0.0.1:0", upstream, credentials, bypass)
    }

    /// The bind address is injectable so tests can prove a startup failure is
    /// reported instead of silently continuing without a forwarder.
    fn start_at(
        bind: &str,
        upstream: UpstreamProxy,
        credentials: NtlmCredentials,
        bypass: BypassList,
    ) -> Result<Self> {
        // The password is generated before the listener exists: a failed
        // random source must never leave an unauthenticated proxy behind.
        let password = Arc::new(generate_password(&mut |buffer| getrandom::fill(buffer))?);
        let listener = std::net::TcpListener::bind(bind)
            .with_context(|| format!("failed to start the loopback NTLM forwarder on {bind}"))?;
        listener
            .set_nonblocking(true)
            .context("failed to configure the loopback NTLM forwarder")?;
        let address = listener
            .local_addr()
            .context("failed to read the loopback NTLM forwarder address")?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("failed to start the loopback NTLM forwarder runtime")?;
        let (shutdown, receiver) = oneshot::channel();
        let (ready, readiness) = std::sync::mpsc::channel();
        let context = Arc::new(ForwardContext {
            upstream,
            credentials,
            bypass,
            password: Arc::clone(&password),
        });
        let thread = thread::Builder::new()
            .name("hapx-ntlm-forwarder".to_owned())
            .spawn(move || run_forwarder(runtime, listener, context, receiver, ready))
            .context("failed to spawn the loopback NTLM forwarder")?;
        readiness
            .recv()
            .map_err(|_| anyhow!("the loopback NTLM forwarder stopped during startup"))?
            .map_err(|error| anyhow!("failed to start the loopback NTLM forwarder: {error}"))?;
        Ok(Self {
            address,
            password,
            shutdown: Some(shutdown),
            thread: Some(thread),
        })
    }

    /// The endpoint without credentials, for diagnostics and tests.
    pub(crate) fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// The endpoint a child tool or hapx's own HTTP client is given. The
    /// temporary password is part of the URL because that is the only
    /// interoperable interface the tools expose.
    pub(crate) fn child_url(&self) -> String {
        format!(
            "http://{LOCAL_PROXY_USER}:{}@{}",
            self.password.as_str(),
            self.address
        )
    }
}

impl fmt::Debug for NtlmForwarder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NtlmForwarder")
            .field("url", &self.url())
            .finish_non_exhaustive()
    }
}

impl Drop for NtlmForwarder {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn generate_password(
    fill: &mut dyn FnMut(&mut [u8]) -> std::result::Result<(), getrandom::Error>,
) -> Result<Zeroizing<String>> {
    let mut bytes = [0u8; PASSWORD_BYTES];
    fill(&mut bytes).map_err(|error| {
        anyhow!(
            "the operating system random source failed, so no NTLM forwarder was started: {error}"
        )
    })?;
    let mut password = String::with_capacity(PASSWORD_BYTES * 2);
    for byte in bytes {
        password.push_str(&format!("{byte:02x}"));
    }
    bytes.zeroize();
    Ok(Zeroizing::new(password))
}

struct ForwardContext {
    upstream: UpstreamProxy,
    credentials: NtlmCredentials,
    bypass: BypassList,
    password: Arc<Zeroizing<String>>,
}

impl ForwardContext {
    /// Whether the request carries the forwarder's temporary Basic credential.
    ///
    /// Every failure mode is the same `false`: the caller answers `407`. The
    /// fixed generated length is not a secret, so a different length is
    /// rejected before the constant-time comparison.
    fn authorize(&self, headers: &HeaderMap) -> bool {
        let mut values = headers.get_all(PROXY_AUTHORIZATION).iter();
        let Some(value) = values.next() else {
            return false;
        };
        if values.next().is_some() {
            return false;
        }
        let Some(value) = value.to_str().ok() else {
            return false;
        };
        let Some((user, password)) = decode_basic(value) else {
            return false;
        };
        let user_ok = user.as_bytes().ct_eq(LOCAL_PROXY_USER.as_bytes());
        let password_ok = password.as_bytes().ct_eq(self.password.as_bytes());
        bool::from(user_ok & password_ok)
    }
}

/// Decode one `Basic` credential. Nothing is returned for another scheme,
/// malformed base64, non-UTF-8 bytes or a value over the limits.
fn decode_basic(value: &str) -> Option<(Zeroizing<String>, Zeroizing<String>)> {
    if value.len() > MAX_AUTH_HEADER_BYTES {
        return None;
    }
    let mut parts = value.split_whitespace();
    let scheme = parts.next()?;
    let token = parts.next()?;
    if parts.next().is_some() || !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    if token.len() > MAX_ENCODED_CREDENTIALS {
        return None;
    }
    let decoded = BASE64.decode(token).ok()?;
    if decoded.len() > MAX_ENCODED_CREDENTIALS {
        return None;
    }
    let text = String::from_utf8(decoded).ok()?;
    let (user, password) = text.split_once(':')?;
    Some((
        Zeroizing::new(user.to_owned()),
        Zeroizing::new(password.to_owned()),
    ))
}

fn run_forwarder(
    runtime: tokio::runtime::Runtime,
    listener: std::net::TcpListener,
    context: Arc<ForwardContext>,
    shutdown: oneshot::Receiver<()>,
    ready: std::sync::mpsc::Sender<std::result::Result<(), String>>,
) {
    let local = LocalSet::new();
    local.block_on(&runtime, async move {
        let listener = match TcpListener::from_std(listener) {
            Ok(listener) => {
                let _ = ready.send(Ok(()));
                listener
            }
            Err(error) => {
                let _ = ready.send(Err(error.to_string()));
                return;
            }
        };
        serve(listener, context, shutdown).await;
    });
}

async fn serve(
    listener: TcpListener,
    context: Arc<ForwardContext>,
    mut shutdown: oneshot::Receiver<()>,
) {
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { break };
                let context = Arc::clone(&context);
                tokio::task::spawn_local(async move {
                    let slot = Arc::new(Mutex::new(None));
                    let service = service_fn(move |request| {
                        let context = Arc::clone(&context);
                        let slot = Arc::clone(&slot);
                        async move { Ok::<_, Infallible>(handle(request, context, slot).await) }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades()
                        .await;
                });
            }
        }
    }
}

/// A proxy request destination, validated before any dial or lookup.
#[derive(Clone, Debug)]
struct Target {
    host: String,
    port: u16,
    scheme: &'static str,
}

impl Target {
    fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn default_port(&self) -> bool {
        (self.scheme == "http" && self.port == 80) || (self.scheme == "https" && self.port == 443)
    }

    fn absolute_uri(&self, path_and_query: &str) -> String {
        let authority = if self.default_port() {
            if self.host.contains(':') {
                format!("[{}]", self.host)
            } else {
                self.host.clone()
            }
        } else {
            self.authority()
        };
        format!("{}://{authority}{path_and_query}", self.scheme)
    }
}

async fn handle(
    request: Request<Incoming>,
    context: Arc<ForwardContext>,
    upstream: Arc<Mutex<Option<UpstreamConnection>>>,
) -> Response<ProxyBody> {
    if !context.authorize(request.headers()) {
        return proxy_authentication_required();
    }
    let Some(target) = target_of(&request) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "the proxy request has no valid target",
        );
    };
    if request.method() == Method::CONNECT {
        return connect_tunnel_request(request, target, context, upstream).await;
    }
    forward_http(request, target, context, upstream).await
}

fn proxy_authentication_required() -> Response<ProxyBody> {
    let mut response = Response::new(empty_body());
    *response.status_mut() = StatusCode::PROXY_AUTHENTICATION_REQUIRED;
    response.headers_mut().insert(
        PROXY_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"hapx-session\""),
    );
    response
}

fn error_response(status: StatusCode, message: &str) -> Response<ProxyBody> {
    let mut response = Response::new(full_body(format!("{message}\n")));
    *response.status_mut() = status;
    response
}

fn empty_body() -> ProxyBody {
    Full::new(Bytes::new())
        .map_err(|never: Infallible| match never {})
        .boxed()
}

fn full_body(bytes: impl Into<Bytes>) -> ProxyBody {
    Full::new(bytes.into())
        .map_err(|never: Infallible| match never {})
        .boxed()
}

/// Resolve the destination of a proxy request without dialling anything.
///
/// Plain proxy requests must use an `http` absolute URI (or an origin-form URI
/// plus `Host`); HTTPS targets use CONNECT. Any other scheme is refused rather
/// than guessed. `http::Uri` cannot carry userinfo, so a credential-bearing
/// target URL is rejected by the parser.
fn target_of(request: &Request<Incoming>) -> Option<Target> {
    if request.method() == Method::CONNECT {
        let authority = request.uri().authority()?;
        let host = authority.host();
        if !valid_host(host) {
            return None;
        }
        return Some(Target {
            host: host.to_ascii_lowercase(),
            port: authority.port_u16().unwrap_or(443),
            scheme: "https",
        });
    }
    let uri = request.uri();
    match uri.scheme_str() {
        Some("http") => {
            let authority = uri.authority()?;
            if !valid_host(authority.host()) {
                return None;
            }
            Some(Target {
                host: authority.host().to_ascii_lowercase(),
                port: authority.port_u16().unwrap_or(80),
                scheme: "http",
            })
        }
        Some(_) => None,
        None => {
            let authority = request.headers().get(HOST)?.to_str().ok()?;
            let authority = authority.parse::<hyper::http::uri::Authority>().ok()?;
            if !valid_host(authority.host()) {
                return None;
            }
            Some(Target {
                host: authority.host().to_ascii_lowercase(),
                port: authority.port_u16().unwrap_or(80),
                scheme: "http",
            })
        }
    }
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && !host
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
}

async fn forward_http(
    request: Request<Incoming>,
    target: Target,
    context: Arc<ForwardContext>,
    upstream: Arc<Mutex<Option<UpstreamConnection>>>,
) -> Response<ProxyBody> {
    let method = request.method().clone();
    let path_and_query = request
        .uri()
        .path_and_query()
        .map(|value| value.as_str().to_owned())
        .unwrap_or_else(|| "/".to_owned());
    let headers = forwarded_request_headers(request.headers());
    let body = match Limited::new(request.into_body(), MAX_BODY_BYTES)
        .collect()
        .await
    {
        Ok(collected) => collected.to_bytes(),
        Err(_) => {
            return error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "the proxy request body could not be read within the limit",
            );
        }
    };
    let outbound = OutboundRequest {
        method: method.clone(),
        headers,
        body,
        target: target.clone(),
        path_and_query,
    };
    let response = if context.bypass.matches(&target.host, target.port) {
        send_direct(&outbound).await
    } else {
        send_via_upstream(&outbound, &context, &upstream).await
    };
    match response {
        Ok(response) => forward_response(response, &method),
        Err(Failure::Timeout) => error_response(
            StatusCode::GATEWAY_TIMEOUT,
            "the proxy request did not complete within the time limit",
        ),
        Err(Failure::Closed) => error_response(
            StatusCode::BAD_GATEWAY,
            "the upstream proxy connection failed",
        ),
        Err(Failure::Message(message)) => error_response(StatusCode::BAD_GATEWAY, message),
    }
}

fn forwarded_request_headers(source: &HeaderMap) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let connection_tokens = connection_tokens(source);
    for (name, value) in source {
        if name == PROXY_AUTHORIZATION
            || name == PROXY_CONNECTION
            || name == CONNECTION
            || name == KEEP_ALIVE
            || name == TE
            || name == TRAILER
            || name == UPGRADE
            || connection_tokens.iter().any(|token| token == name.as_str())
        {
            continue;
        }
        headers.append(name.clone(), value.clone());
    }
    headers
}

fn connection_tokens(headers: &HeaderMap) -> Vec<String> {
    let mut tokens = Vec::new();
    for value in headers.get_all(CONNECTION) {
        let Ok(value) = value.to_str() else { continue };
        for token in value.split(',') {
            let token = token.trim();
            if !token.is_empty() {
                tokens.push(token.to_ascii_lowercase());
            }
        }
    }
    tokens
}

struct OutboundRequest {
    method: Method,
    headers: HeaderMap,
    body: Bytes,
    target: Target,
    path_and_query: String,
}

impl OutboundRequest {
    fn build(&self, absolute: bool, auth: Option<&str>) -> Result<Request<Full<Bytes>>, Failure> {
        let uri = if absolute {
            self.target.absolute_uri(&self.path_and_query)
        } else {
            self.path_and_query.clone()
        };
        let uri = uri
            .parse()
            .map_err(|_| Failure::Message("the request target is not a valid URI"))?;
        let mut request = Request::new(Full::new(self.body.clone()));
        *request.method_mut() = self.method.clone();
        *request.uri_mut() = uri;
        *request.version_mut() = hyper::Version::HTTP_11;
        *request.headers_mut() = self.headers.clone();
        // The target authority is the request line's authority; a conflicting
        // Host header would let the proxy and the target disagree.
        let authority = HeaderValue::try_from(self.target.authority())
            .map_err(|_| Failure::Message("the request target is not a valid authority"))?;
        request.headers_mut().insert(HOST, authority);
        if let Some(auth) = auth {
            let token = HeaderValue::try_from(auth)
                .map_err(|_| Failure::Message("the NTLM token is not a valid header value"))?;
            request.headers_mut().insert(PROXY_AUTHORIZATION, token);
        }
        Ok(request)
    }

    fn connect(authority: &str, auth: Option<&str>) -> Result<Request<Full<Bytes>>, Failure> {
        let uri = hyper::http::uri::Uri::builder()
            .authority(authority)
            .build()
            .map_err(|_| Failure::Message("the CONNECT target is not a valid authority"))?;
        let mut request = Request::new(Full::new(Bytes::new()));
        *request.method_mut() = Method::CONNECT;
        *request.uri_mut() = uri;
        *request.version_mut() = hyper::Version::HTTP_11;
        let host = HeaderValue::try_from(authority)
            .map_err(|_| Failure::Message("the CONNECT target is not a valid authority"))?;
        request.headers_mut().insert(HOST, host);
        if let Some(auth) = auth {
            let token = HeaderValue::try_from(auth)
                .map_err(|_| Failure::Message("the NTLM token is not a valid header value"))?;
            request.headers_mut().insert(PROXY_AUTHORIZATION, token);
        }
        Ok(request)
    }
}

enum Failure {
    Timeout,
    /// The upstream socket is gone (closed by the proxy or idle-closed).
    Closed,
    Message(&'static str),
}

impl From<hyper::Error> for Failure {
    fn from(_: hyper::Error) -> Self {
        Self::Closed
    }
}

async fn connect_tcp(authority: &str) -> Result<TcpStream, Failure> {
    match timeout(CONNECT_TIMEOUT, TcpStream::connect(authority)).await {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            Ok(stream)
        }
        Ok(Err(_)) => Err(Failure::Message("the upstream proxy could not be reached")),
        Err(_) => Err(Failure::Timeout),
    }
}

/// One upstream proxy connection. NTLM authenticates this connection, not the
/// requests on it.
struct UpstreamConnection {
    sender: hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    session: Option<NtlmSession>,
    authenticated: bool,
    /// The proxy answered with `Connection: close`; the connection must not be
    /// reused for the next request on the downstream connection.
    close_after_response: bool,
}

async fn open_upstream(upstream: &UpstreamProxy) -> Result<UpstreamConnection, Failure> {
    let stream = connect_tcp(upstream.authority()).await?;
    let (sender, connection) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(stream))
        .await
        .map_err(Failure::from)?;
    // The connection task drives the socket. It ends when the proxy closes
    // the connection or this process drops the sender; `send_request` then
    // reports the closed connection instead of hanging.
    tokio::task::spawn_local(async move {
        let _ = connection.with_upgrades().await;
    });
    Ok(UpstreamConnection {
        sender,
        session: None,
        authenticated: false,
        close_after_response: false,
    })
}

async fn send_via_upstream(
    request: &OutboundRequest,
    context: &ForwardContext,
    slot: &Mutex<Option<UpstreamConnection>>,
) -> Result<Response<Incoming>, Failure> {
    // hyper polls one request at a time on a downstream connection, so the
    // cached upstream connection is never borrowed concurrently.
    let mut guard = slot.lock().await;
    let mut reused = false;
    if let Some(connection) = guard.as_ref() {
        if connection.close_after_response || connection.sender.is_closed() {
            // The proxy closed the authenticated connection after the previous
            // response; the next request needs a fresh handshake.
            *guard = None;
        } else {
            reused = true;
        }
    }
    if guard.is_none() {
        *guard = Some(open_upstream(&context.upstream).await?);
    }
    let connection = guard.as_mut().expect("the slot was just filled");
    let result = send_on_connection(connection, request, context).await;
    if let Err(Failure::Closed) = result {
        // An idle-closed connection can fail its first send. Retry once on a
        // fresh connection and a fresh NTLM session; a second failure is real.
        *guard = None;
        if reused {
            let mut fresh = open_upstream(&context.upstream).await?;
            let result = send_on_connection(&mut fresh, request, context).await;
            if result.is_ok() {
                *guard = Some(fresh);
            }
            return result;
        }
    } else if result.is_err() {
        *guard = None;
    }
    result
}

async fn send_on_connection(
    connection: &mut UpstreamConnection,
    request: &OutboundRequest,
    context: &ForwardContext,
) -> Result<Response<Incoming>, Failure> {
    let initial = send_request(connection, request.build(true, None)?).await?;
    if connection.authenticated {
        if initial.status() != StatusCode::PROXY_AUTHENTICATION_REQUIRED {
            connection.close_after_response = upstream_wants_close(initial.headers());
            return Ok(initial);
        }
        discard(initial).await?;
        return Err(Failure::Message(
            "the upstream proxy rejected an authenticated connection",
        ));
    }
    if initial.status() != StatusCode::PROXY_AUTHENTICATION_REQUIRED {
        connection.authenticated = true;
        connection.close_after_response = upstream_wants_close(initial.headers());
        return Ok(initial);
    }
    handshake(connection, request, context, initial).await
}

/// Answer the proxy's 407 sequence with Type 1 and Type 3 messages.
async fn handshake(
    connection: &mut UpstreamConnection,
    request: &OutboundRequest,
    context: &ForwardContext,
    initial: Response<Incoming>,
) -> Result<Response<Incoming>, Failure> {
    let challenges = proxy_challenges(&initial);
    discard(initial).await?;
    let target_name = format!("HTTP/{}", context.upstream.host());
    let mut session = NtlmSession::new(&context.credentials, &target_name)
        .map_err(|_| Failure::Message("the NTLM handshake could not be initialised"))?;
    if let Some(token) = ntlm_token(&challenges) {
        let answer = session
            .authenticate(&decode_token(token)?)
            .map_err(|_| Failure::Message("the NTLM challenge could not be answered"))?;
        let response = send_request(
            connection,
            request.build(true, Some(&format!("NTLM {answer}")))?,
        )
        .await?;
        return finish(connection, session, response).await;
    }
    if !offers_ntlm(&challenges) {
        return Err(Failure::Message(
            "the upstream proxy does not offer NTLM proxy authentication; hapx does not fall \
             back to Basic or to a direct connection",
        ));
    }
    let negotiate = session
        .negotiate()
        .map_err(|_| Failure::Message("the NTLM negotiation could not be created"))?;
    let response = send_request(
        connection,
        request.build(true, Some(&format!("NTLM {negotiate}")))?,
    )
    .await?;
    if response.status() != StatusCode::PROXY_AUTHENTICATION_REQUIRED {
        discard(response).await?;
        return Err(Failure::Message(
            "the upstream proxy did not send an NTLM challenge",
        ));
    }
    let challenges = proxy_challenges(&response);
    discard(response).await?;
    let Some(token) = ntlm_token(&challenges) else {
        return Err(Failure::Message(
            "the upstream proxy did not send an NTLM challenge",
        ));
    };
    let answer = session
        .authenticate(&decode_token(token)?)
        .map_err(|_| Failure::Message("the NTLM challenge could not be answered"))?;
    let response = send_request(
        connection,
        request.build(true, Some(&format!("NTLM {answer}")))?,
    )
    .await?;
    finish(connection, session, response).await
}

async fn finish(
    connection: &mut UpstreamConnection,
    session: NtlmSession,
    response: Response<Incoming>,
) -> Result<Response<Incoming>, Failure> {
    if response.status() == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
        discard(response).await?;
        return Err(Failure::Message(
            "the upstream proxy rejected the NTLM credentials; the request was not retried \
             directly",
        ));
    }
    connection.session = Some(session);
    connection.authenticated = true;
    connection.close_after_response = upstream_wants_close(response.headers());
    Ok(response)
}

/// Whether the proxy asked for the connection to close after this response.
fn upstream_wants_close(headers: &HeaderMap) -> bool {
    connection_tokens(headers)
        .iter()
        .any(|token| token == "close")
        || headers
            .get_all(PROXY_CONNECTION)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| value.eq_ignore_ascii_case("close"))
}

async fn send_request(
    connection: &mut UpstreamConnection,
    request: Request<Full<Bytes>>,
) -> Result<Response<Incoming>, Failure> {
    match timeout(IO_TIMEOUT, connection.sender.send_request(request)).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(_)) => Err(Failure::Closed),
        Err(_) => Err(Failure::Timeout),
    }
}

async fn discard(response: Response<Incoming>) -> Result<(), Failure> {
    match timeout(
        IO_TIMEOUT,
        Limited::new(response.into_body(), MAX_DISCARD_BYTES).collect(),
    )
    .await
    {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(_)) => Err(Failure::Message(
            "the upstream proxy sent an unreadable authentication response",
        )),
        Err(_) => Err(Failure::Timeout),
    }
}

/// Every `Proxy-Authenticate` value, split at commas. Values are only used as
/// schemes and base64 tokens; they are never logged.
fn proxy_challenges(response: &Response<Incoming>) -> Vec<String> {
    response
        .headers()
        .get_all(PROXY_AUTHENTICATE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim).map(str::to_owned))
        .collect()
}

/// The base64 token of the first `NTLM <token>` challenge.
fn ntlm_token(challenges: &[String]) -> Option<&str> {
    challenges.iter().find_map(|challenge| {
        let mut parts = challenge.split_whitespace();
        if !parts
            .next()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("NTLM"))
        {
            return None;
        }
        parts.next()
    })
}

/// Whether a bare `NTLM` challenge asks for the Type 1 message first.
fn offers_ntlm(challenges: &[String]) -> bool {
    challenges.iter().any(|challenge| {
        challenge
            .split_whitespace()
            .next()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("NTLM"))
    })
}

fn decode_token(token: &str) -> Result<Vec<u8>, Failure> {
    if token.len() > MAX_ENCODED_CREDENTIALS {
        return Err(Failure::Message(
            "the upstream proxy sent an oversized NTLM token",
        ));
    }
    BASE64
        .decode(token)
        .map_err(|_| Failure::Message("the upstream proxy sent an invalid NTLM token"))
}

async fn send_direct(request: &OutboundRequest) -> Result<Response<Incoming>, Failure> {
    let stream = connect_tcp(&request.target.authority()).await?;
    let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(stream))
        .await
        .map_err(Failure::from)?;
    tokio::task::spawn_local(async move {
        let _ = connection.await;
    });
    match timeout(IO_TIMEOUT, sender.send_request(request.build(false, None)?)).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(_)) => Err(Failure::Message("the target connection failed")),
        Err(_) => Err(Failure::Timeout),
    }
}

fn forward_response(response: Response<Incoming>, method: &Method) -> Response<ProxyBody> {
    let (parts, body) = response.into_parts();
    let bodiless = *method == Method::HEAD
        || parts.status == StatusCode::NO_CONTENT
        || parts.status == StatusCode::NOT_MODIFIED;
    let connection_tokens = connection_tokens(&parts.headers);
    let mut output = Response::new(if bodiless {
        empty_body()
    } else {
        body.map_err(|error| Box::new(error) as BoxError).boxed()
    });
    *output.status_mut() = parts.status;
    let mut has_length = false;
    for (name, value) in parts.headers.iter() {
        if name == CONNECTION
            || name == PROXY_CONNECTION
            || name == KEEP_ALIVE
            || name == TE
            || name == TRAILER
            || name == UPGRADE
            || name == PROXY_AUTHENTICATE
            || name == PROXY_AUTHORIZATION
            || connection_tokens.iter().any(|token| token == name.as_str())
        {
            continue;
        }
        if name == TRANSFER_ENCODING {
            continue;
        }
        has_length |= name == CONTENT_LENGTH;
        output.headers_mut().append(name.clone(), value.clone());
    }
    // hyper re-encodes the body it was given. A close-delimited upstream body
    // has no length for hyper to reuse, and a GET with an unknown length would
    // be sent as empty, so every streamed response is explicitly chunked.
    if !bodiless && !has_length {
        output
            .headers_mut()
            .insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
    }
    output
}

async fn connect_tunnel_request(
    mut request: Request<Incoming>,
    target: Target,
    context: Arc<ForwardContext>,
    upstream: Arc<Mutex<Option<UpstreamConnection>>>,
) -> Response<ProxyBody> {
    let downstream = hyper::upgrade::on(&mut request);
    if context.bypass.matches(&target.host, target.port) {
        return match connect_tcp(&target.authority()).await {
            Ok(stream) => {
                tunnel(downstream, stream);
                established()
            }
            Err(Failure::Timeout) => error_response(
                StatusCode::GATEWAY_TIMEOUT,
                "the target did not connect within the time limit",
            ),
            Err(Failure::Closed) => {
                error_response(StatusCode::BAD_GATEWAY, "the target connection failed")
            }
            Err(Failure::Message(message)) => error_response(StatusCode::BAD_GATEWAY, message),
        };
    }
    // A tunnel consumes the upstream connection, so it never shares the
    // keep-alive slot used by plain requests on this downstream connection.
    drop(upstream);
    let mut connection = match open_upstream(&context.upstream).await {
        Ok(connection) => connection,
        Err(Failure::Timeout) => {
            return error_response(
                StatusCode::GATEWAY_TIMEOUT,
                "the upstream proxy did not connect within the time limit",
            );
        }
        Err(Failure::Closed) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                "the upstream proxy connection failed",
            );
        }
        Err(Failure::Message(message)) => {
            return error_response(StatusCode::BAD_GATEWAY, message);
        }
    };
    let outbound = OutboundRequest {
        method: Method::CONNECT,
        headers: HeaderMap::new(),
        body: Bytes::new(),
        target: target.clone(),
        path_and_query: String::new(),
    };
    let result = connect_upstream_tunnel(&mut connection, &outbound, &context).await;
    match result {
        Ok(response) => {
            let upstream = hyper::upgrade::on(response);
            tunnel_upgrades(downstream, upstream);
            established()
        }
        Err(Failure::Timeout) => error_response(
            StatusCode::GATEWAY_TIMEOUT,
            "the upstream proxy did not answer the tunnel request within the time limit",
        ),
        Err(Failure::Closed) => error_response(
            StatusCode::BAD_GATEWAY,
            "the upstream proxy connection failed",
        ),
        Err(Failure::Message(message)) => error_response(StatusCode::BAD_GATEWAY, message),
    }
}

async fn connect_upstream_tunnel(
    connection: &mut UpstreamConnection,
    request: &OutboundRequest,
    context: &ForwardContext,
) -> Result<Response<Incoming>, Failure> {
    let initial = send_request(
        connection,
        OutboundRequest::connect(&request.target.authority(), None)?,
    )
    .await?;
    if initial.status() != StatusCode::PROXY_AUTHENTICATION_REQUIRED {
        return Ok(initial);
    }
    let challenges = proxy_challenges(&initial);
    discard(initial).await?;
    let mut session = NtlmSession::new(
        &context.credentials,
        &format!("HTTP/{}", context.upstream.host()),
    )
    .map_err(|_| Failure::Message("the NTLM handshake could not be initialised"))?;
    let authority = request.target.authority();
    let response = if let Some(token) = ntlm_token(&challenges) {
        let answer = session
            .authenticate(&decode_token(token)?)
            .map_err(|_| Failure::Message("the NTLM challenge could not be answered"))?;
        send_request(
            connection,
            OutboundRequest::connect(&authority, Some(&format!("NTLM {answer}")))?,
        )
        .await?
    } else if offers_ntlm(&challenges) {
        let negotiate = session
            .negotiate()
            .map_err(|_| Failure::Message("the NTLM negotiation could not be created"))?;
        let response = send_request(
            connection,
            OutboundRequest::connect(&authority, Some(&format!("NTLM {negotiate}")))?,
        )
        .await?;
        if response.status() != StatusCode::PROXY_AUTHENTICATION_REQUIRED {
            discard(response).await?;
            return Err(Failure::Message(
                "the upstream proxy did not send an NTLM challenge",
            ));
        }
        let challenges = proxy_challenges(&response);
        discard(response).await?;
        let Some(token) = ntlm_token(&challenges) else {
            return Err(Failure::Message(
                "the upstream proxy did not send an NTLM challenge",
            ));
        };
        let answer = session
            .authenticate(&decode_token(token)?)
            .map_err(|_| Failure::Message("the NTLM challenge could not be answered"))?;
        send_request(
            connection,
            OutboundRequest::connect(&authority, Some(&format!("NTLM {answer}")))?,
        )
        .await?
    } else {
        return Err(Failure::Message(
            "the upstream proxy does not offer NTLM proxy authentication; hapx does not fall \
             back to Basic or to a direct connection",
        ));
    };
    if response.status() == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
        discard(response).await?;
        return Err(Failure::Message(
            "the upstream proxy rejected the NTLM credentials; the tunnel was not opened",
        ));
    }
    connection.session = Some(session);
    connection.authenticated = true;
    connection.close_after_response = upstream_wants_close(response.headers());
    Ok(response)
}

fn established() -> Response<ProxyBody> {
    let mut response = Response::new(empty_body());
    *response.status_mut() = StatusCode::OK;
    response
}

fn tunnel<U>(downstream: OnUpgrade, upstream: U)
where
    U: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    tokio::task::spawn_local(async move {
        let Ok(downstream) = downstream.await else {
            return;
        };
        let mut downstream = TokioIo::new(downstream);
        let mut upstream = upstream;
        let _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await;
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut downstream).await;
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut upstream).await;
    });
}

fn tunnel_upgrades(downstream: OnUpgrade, upstream: OnUpgrade) {
    tokio::task::spawn_local(async move {
        let (Ok(downstream), Ok(upstream)) = (downstream.await, upstream.await) else {
            return;
        };
        let mut downstream = TokioIo::new(downstream);
        let mut upstream = TokioIo::new(upstream);
        let _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await;
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut downstream).await;
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut upstream).await;
    });
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read as _, Write as _},
        net::{SocketAddr, TcpListener, TcpStream},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };

    use hmac::{Hmac, KeyInit as _, Mac as _};
    use md4::{Digest as _, Md4};
    use md5::Md5;
    use url::Url;

    use super::*;
    use crate::{
        cli::{ProxyArgs, ProxyAuthChoice},
        http::HttpClient,
        proxy::{ProxyConfig, ProxyPlan},
    };

    const NTLM_SIGNATURE: &[u8; 8] = b"NTLMSSP\0";
    const MESSAGE_CHALLENGE: u32 = 2;
    const MESSAGE_NEGOTIATE: u32 = 1;
    const MESSAGE_AUTHENTICATE: u32 = 3;
    const NEGOTIATE_FLAGS: u32 = 0x2089_0205;
    const KEY_EXCH: u32 = 0x0000_0400;

    type HmacMd5 = Hmac<Md5>;

    fn utf16le(text: &str) -> Vec<u8> {
        text.encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()
    }

    fn nt_hash(password: &str) -> [u8; 16] {
        Md4::digest(utf16le(password)).into()
    }

    fn hmac_md5(key: &[u8], message: &[u8]) -> [u8; 16] {
        let mut mac = HmacMd5::new_from_slice(key).expect("HMAC accepts any key length");
        mac.update(message);
        mac.finalize().into_bytes().into()
    }

    /// The NTLMv2 key from MS-NLMP 3.3.2, computed independently of `sspi`.
    fn ntlm_v2_key(user: &str, domain: &str, password: &str) -> [u8; 16] {
        hmac_md5(
            &nt_hash(password),
            &utf16le(&format!("{}{}", user.to_uppercase(), domain)),
        )
    }

    fn security_buffer(message: &[u8], at: usize) -> Option<&[u8]> {
        if message.len() < at + 8 {
            return None;
        }
        let length = usize::from(u16::from_le_bytes([message[at], message[at + 1]]));
        let offset = u32::from_le_bytes(message[at + 4..at + 8].try_into().ok()?) as usize;
        message.get(offset..offset + length)
    }

    /// Verify an NTLMv2 Type 3 response and its MIC against the published
    /// construction, using only the Type 1/2 bytes observed on the wire.
    fn verify_type3(type1: &[u8], type2: &[u8], type3: &[u8], expected: &Expected) -> bool {
        if type3.len() < 88 || type3[..8] != *NTLM_SIGNATURE {
            return false;
        }
        let Some(nt_response) = security_buffer(type3, 20) else {
            return false;
        };
        if nt_response.len() < 16 || type2.len() < 32 {
            return false;
        }
        let proof = &nt_response[..16];
        let blob = &nt_response[16..];
        let key = ntlm_v2_key(expected.user, expected.domain, expected.password);
        let mut input = type2[24..32].to_vec();
        input.extend_from_slice(blob);
        if hmac_md5(&key, &input) != *proof {
            return false;
        }
        let flags = u32::from_le_bytes(type3[60..64].try_into().expect("four bytes"));
        if flags & KEY_EXCH != 0 {
            // The production client requests no sealing and therefore no key
            // exchange; the test oracle does not model RC4.
            return false;
        }
        let session_key = hmac_md5(&key, proof);
        let mut message = type1.to_vec();
        message.extend_from_slice(type2);
        let mut authenticate = type3.to_vec();
        authenticate[72..88].fill(0);
        message.extend_from_slice(&authenticate);
        hmac_md5(&session_key, &message) == type3[72..88]
    }

    #[test]
    fn the_independent_oracle_matches_the_published_nt_hash() {
        // MS-NLMP / RFC 1320: the NT hash of "Password".
        assert_eq!(
            nt_hash("password"),
            [
                0x88, 0x46, 0xf7, 0xea, 0xee, 0x8f, 0xb1, 0x17, 0xad, 0x06, 0xbd, 0xd8, 0x30, 0xb7,
                0x58, 0x6c
            ]
        );
    }

    #[test]
    fn the_independent_oracle_rejects_a_tampered_mic() {
        let expected = expected();
        let server_challenge = [0x11; 8];
        let target_info = target_information("CORP", None);
        let type2 = challenge_message(server_challenge, &target_info);
        let (type1, type3) = sspi_messages(&type2);
        assert!(verify_type3(&type1, &type2, &type3, &expected));
        let mut tampered = type3.clone();
        tampered[72] ^= 0xff;
        assert!(!verify_type3(&type1, &type2, &tampered, &expected));
    }

    /// Drive the production adapter directly for the oracle test.
    fn sspi_messages(type2: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let mut session =
            NtlmSession::new(&domain_credentials("sample-secret"), "HTTP/proxy").unwrap();
        let type1 = BASE64.decode(session.negotiate().unwrap()).unwrap();
        let type3 = BASE64.decode(session.authenticate(type2).unwrap()).unwrap();
        (type1, type3)
    }

    fn challenge_message(server_challenge: [u8; 8], target_info: &[u8]) -> Vec<u8> {
        let mut message = Vec::with_capacity(48 + target_info.len());
        message.extend_from_slice(NTLM_SIGNATURE);
        message.extend_from_slice(&MESSAGE_CHALLENGE.to_le_bytes());
        // Empty target-name security buffer (12..20), then flags and nonce.
        message.extend_from_slice(&[0u8; 8]);
        message.extend_from_slice(&NEGOTIATE_FLAGS.to_le_bytes());
        message.extend_from_slice(&server_challenge);
        message.extend_from_slice(&[0u8; 8]);
        message.extend_from_slice(&(target_info.len() as u16).to_le_bytes());
        message.extend_from_slice(&(target_info.len() as u16).to_le_bytes());
        message.extend_from_slice(&48u32.to_le_bytes());
        message.extend_from_slice(target_info);
        message
    }

    fn target_information(domain: &str, timestamp: Option<u64>) -> Vec<u8> {
        let mut info = Vec::new();
        let domain = utf16le(domain);
        info.extend_from_slice(&2u16.to_le_bytes());
        info.extend_from_slice(&(domain.len() as u16).to_le_bytes());
        info.extend_from_slice(&domain);
        if let Some(timestamp) = timestamp {
            info.extend_from_slice(&7u16.to_le_bytes());
            info.extend_from_slice(&8u16.to_le_bytes());
            info.extend_from_slice(&timestamp.to_le_bytes());
        }
        info.extend_from_slice(&[0u8; 4]);
        info
    }

    #[derive(Clone)]
    struct Expected {
        user: &'static str,
        domain: &'static str,
        password: &'static str,
    }

    fn expected() -> Expected {
        Expected {
            user: "proxy-user",
            domain: "CORP",
            password: "sample-secret",
        }
    }

    fn domain_credentials(password: &str) -> NtlmCredentials {
        NtlmCredentials {
            user: "proxy-user".to_owned(),
            password: password.to_owned(),
            domain: Some("CORP".to_owned()),
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Mode {
        Http,
        HttpClose,
        HttpCloseSilent,
        BasicOnly,
        Connect,
        ConnectEarly,
    }

    #[derive(Clone, Debug)]
    struct Recorded {
        method: String,
        target: String,
        authorization: Option<String>,
        body: Vec<u8>,
    }

    struct ProxyState {
        mode: Mode,
        expected: Expected,
        requests: Mutex<Vec<Recorded>>,
        authentications: AtomicUsize,
        connections: AtomicUsize,
        target_hits: AtomicUsize,
        stop: AtomicBool,
        server_challenge: [u8; 8],
        target_info: Vec<u8>,
        target: Option<SocketAddr>,
    }

    struct TestProxy {
        address: SocketAddr,
        state: Arc<ProxyState>,
        thread: Option<JoinHandle<()>>,
    }

    impl TestProxy {
        fn start(mode: Mode, target: Option<SocketAddr>, expected: Expected) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let state = Arc::new(ProxyState {
                mode,
                expected,
                requests: Mutex::new(Vec::new()),
                authentications: AtomicUsize::new(0),
                connections: AtomicUsize::new(0),
                target_hits: AtomicUsize::new(0),
                stop: AtomicBool::new(false),
                server_challenge: [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88],
                target_info: target_information("CORP", Some(0x0102_0304_0506_0708)),
                target,
            });
            let thread_state = Arc::clone(&state);
            let thread = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(15);
                while !thread_state.stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            thread_state.connections.fetch_add(1, Ordering::SeqCst);
                            stream.set_nonblocking(false).unwrap();
                            stream
                                .set_read_timeout(Some(Duration::from_secs(5)))
                                .unwrap();
                            serve(&mut stream, &thread_state);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => return,
                    }
                }
            });
            Self {
                address,
                state,
                thread: Some(thread),
            }
        }

        fn requests(&self) -> Vec<Recorded> {
            self.state.requests.lock().unwrap().clone()
        }

        fn authentications(&self) -> usize {
            self.state.authentications.load(Ordering::SeqCst)
        }

        fn connections(&self) -> usize {
            self.state.connections.load(Ordering::SeqCst)
        }

        fn target_hits(&self) -> usize {
            self.state.target_hits.load(Ordering::SeqCst)
        }
    }

    impl Drop for TestProxy {
        fn drop(&mut self) {
            self.state.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn serve(stream: &mut TcpStream, state: &ProxyState) {
        let mut type1: Option<Vec<u8>> = None;
        let mut authenticated = false;
        loop {
            let Some(record) = read_request(stream) else {
                return;
            };
            state.requests.lock().unwrap().push(record.clone());
            if authenticated {
                if !respond(stream, 200, "OK", b"proxied") {
                    return;
                }
                continue;
            }
            let Some(authorization) = record.authorization else {
                challenge(stream, state, None);
                continue;
            };
            let Some(token) = authorization.strip_prefix("NTLM ") else {
                challenge(stream, state, None);
                continue;
            };
            let Ok(message) = BASE64.decode(token) else {
                challenge(stream, state, None);
                continue;
            };
            let message_type = message
                .get(8..12)
                .and_then(|bytes| bytes.try_into().ok())
                .map(u32::from_le_bytes);
            match message_type {
                Some(MESSAGE_NEGOTIATE) => {
                    type1 = Some(message);
                    let type2 = challenge_message(state.server_challenge, &state.target_info);
                    challenge(stream, state, Some(&type2));
                }
                Some(MESSAGE_AUTHENTICATE) => {
                    let type2 = challenge_message(state.server_challenge, &state.target_info);
                    let valid = type1.as_deref().is_some_and(|type1| {
                        verify_type3(type1, &type2, &message, &state.expected)
                    });
                    if !valid {
                        challenge(stream, state, None);
                        continue;
                    }
                    state.authentications.fetch_add(1, Ordering::SeqCst);
                    authenticated = true;
                    match state.mode {
                        Mode::Connect => {
                            let Some(target) = state.target else {
                                return;
                            };
                            let Ok(upstream) = TcpStream::connect(target) else {
                                return;
                            };
                            state.target_hits.fetch_add(1, Ordering::SeqCst);
                            let _ =
                                stream.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
                            relay_tunnel(stream, upstream);
                            return;
                        }
                        Mode::ConnectEarly => {
                            let _ = stream
                                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\npong");
                            return;
                        }
                        Mode::Http | Mode::BasicOnly => {
                            if !respond(stream, 200, "OK", b"proxied") {
                                return;
                            }
                        }
                        Mode::HttpClose => {
                            let _ = respond_close(stream);
                            return;
                        }
                        Mode::HttpCloseSilent => {
                            let _ = respond(stream, 200, "OK", b"proxied");
                            return;
                        }
                    }
                }
                _ => challenge(stream, state, None),
            }
        }
    }

    fn relay_tunnel(stream: &mut TcpStream, mut upstream: TcpStream) {
        let mut client_read = stream.try_clone().unwrap();
        let mut upstream_write = upstream.try_clone().unwrap();
        let pump = thread::spawn(move || {
            let _ = std::io::copy(&mut client_read, &mut upstream_write);
            let _ = upstream_write.shutdown(std::net::Shutdown::Write);
        });
        let _ = std::io::copy(&mut upstream, stream);
        let _ = stream.shutdown(std::net::Shutdown::Both);
        let _ = pump.join();
    }

    fn challenge(stream: &mut TcpStream, state: &ProxyState, message: Option<&[u8]>) {
        let header = match (state.mode, message) {
            (Mode::BasicOnly, _) => "Proxy-Authenticate: Basic realm=\"test\"".to_owned(),
            (_, Some(message)) => format!("Proxy-Authenticate: NTLM {}", BASE64.encode(message)),
            (_, None) => "Proxy-Authenticate: NTLM".to_owned(),
        };
        let _ = write!(
            stream,
            "HTTP/1.1 407 Proxy Authentication Required\r\n{header}\r\nContent-Length: 0\r\n\r\n"
        );
    }

    fn respond_close(stream: &mut TcpStream) -> bool {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nproxied"
        )
        .is_ok()
    }

    fn respond(stream: &mut TcpStream, status: u16, reason: &str, body: &[u8]) -> bool {
        write!(
            stream,
            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .is_ok()
            && stream.write_all(body).is_ok()
    }

    fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
        let (head, leftover) = read_head(stream)?;
        let text = String::from_utf8_lossy(&head);
        let mut parts = text.lines().next()?.split_whitespace();
        let method = parts.next()?.to_owned();
        let target = parts.next()?.to_owned();
        let authorization = text.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("proxy-authorization")
                .then(|| value.trim().to_owned())
        });
        let body = read_body(stream, &head, leftover);
        Some(Recorded {
            method,
            target,
            authorization,
            body,
        })
    }

    fn read_head(stream: &mut TcpStream) -> Option<(Vec<u8>, Vec<u8>)> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 512];
        loop {
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                let rest = buffer.split_off(position + 4);
                return Some((buffer, rest));
            }
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return None,
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            }
        }
    }

    fn read_body(stream: &mut TcpStream, head: &[u8], mut body: Vec<u8>) -> Vec<u8> {
        let text = String::from_utf8_lossy(head);
        if text
            .lines()
            .any(|line| line.to_ascii_lowercase().starts_with("transfer-encoding:"))
        {
            return read_chunked(stream, body);
        }
        let length = text.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        });
        let Some(length) = length else {
            return Vec::new();
        };
        let mut chunk = [0u8; 1024];
        while body.len() < length {
            let Ok(read) = stream.read(&mut chunk) else {
                break;
            };
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
        }
        body.truncate(length);
        body
    }

    fn read_chunked(stream: &mut TcpStream, mut buffer: Vec<u8>) -> Vec<u8> {
        let mut body = Vec::new();
        loop {
            let Some(line) = read_line(stream, &mut buffer) else {
                return body;
            };
            let Ok(size) = usize::from_str_radix(line.trim(), 16) else {
                return body;
            };
            if size == 0 {
                return body;
            }
            let Some(mut chunk) = take_bytes(stream, &mut buffer, size) else {
                return body;
            };
            body.append(&mut chunk);
            let _ = take_bytes(stream, &mut buffer, 2);
        }
    }

    fn read_line(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> Option<String> {
        let mut line = Vec::new();
        loop {
            let byte = take_bytes(stream, buffer, 1)?;
            if byte[0] == b'\r' {
                let _ = take_bytes(stream, buffer, 1);
                return Some(String::from_utf8_lossy(&line).into_owned());
            }
            line.push(byte[0]);
        }
    }

    fn take_bytes(stream: &mut TcpStream, buffer: &mut Vec<u8>, count: usize) -> Option<Vec<u8>> {
        while buffer.len() < count {
            let mut chunk = [0u8; 1024];
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        Some(buffer.drain(..count).collect())
    }

    struct EchoTarget {
        address: SocketAddr,
        hits: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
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
            let thread = thread::spawn(move || {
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
                                let mut sink = [0u8; 64];
                                while let Ok(read) = stream.read(&mut sink) {
                                    if read == 0 {
                                        break;
                                    }
                                }
                            }
                            return;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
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

    struct HttpOrigin {
        address: SocketAddr,
        hits: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl HttpOrigin {
        fn start(body: &'static str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_hits = Arc::clone(&hits);
            let thread_stop = Arc::clone(&stop);
            let thread = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !thread_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            thread_hits.fetch_add(1, Ordering::SeqCst);
                            stream.set_nonblocking(false).unwrap();
                            stream
                                .set_read_timeout(Some(Duration::from_secs(2)))
                                .unwrap();
                            let mut buffer = [0u8; 4096];
                            let _ = stream.read(&mut buffer);
                            let _ = write!(
                                stream,
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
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

        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }
    }

    impl Drop for HttpOrigin {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn start_forwarder(
        proxy: &TestProxy,
        credentials: NtlmCredentials,
        bypass: &str,
    ) -> NtlmForwarder {
        NtlmForwarder::start(
            UpstreamProxy::new(proxy.address.to_string()),
            credentials,
            BypassList::parse(bypass).unwrap(),
        )
        .unwrap()
    }

    fn child_url(forwarder: &NtlmForwarder) -> Url {
        Url::parse(&forwarder.child_url()).unwrap()
    }

    fn basic_from_url(raw: &str) -> String {
        let url = Url::parse(raw).unwrap();
        format!(
            "Basic {}",
            BASE64.encode(format!(
                "{}:{}",
                url.username(),
                url.password().expect("a temporary password")
            ))
        )
    }

    fn basic(forwarder: &NtlmForwarder) -> String {
        basic_from_url(&forwarder.child_url())
    }

    fn open_url(raw: &str) -> TcpStream {
        let url = Url::parse(raw).unwrap();
        let stream = TcpStream::connect((
            url.host_str().unwrap(),
            url.port().expect("an ephemeral port"),
        ))
        .unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
    }

    fn open(forwarder: &NtlmForwarder) -> TcpStream {
        open_url(&forwarder.child_url())
    }

    fn write_request(stream: &mut TcpStream, request: &str) {
        stream.write_all(request.as_bytes()).unwrap();
    }

    fn read_response(stream: &mut TcpStream) -> (String, Vec<u8>) {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") else {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0, "the forwarder closed before a response head");
                buffer.extend_from_slice(&chunk[..read]);
                continue;
            };
            let headers = String::from_utf8_lossy(&buffer[..end]).into_owned();
            let length = headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            });
            let length = length.unwrap_or(0);
            while buffer.len() < end + 4 + length {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0, "the forwarder closed before the response body");
                buffer.extend_from_slice(&chunk[..read]);
            }
            let body = buffer[end + 4..end + 4 + length].to_vec();
            return (headers, body);
        }
    }

    fn proxy_get_url(raw_url: &str, target: &str, auth: &str) -> (String, Vec<u8>) {
        let mut stream = open_url(raw_url);
        write_request(
            &mut stream,
            &format!(
                "GET {target} HTTP/1.1\r\nHost: example.test\r\nProxy-Authorization: {auth}\r\nConnection: close\r\n\r\n"
            ),
        );
        read_response(&mut stream)
    }

    fn proxy_get(forwarder: &NtlmForwarder, target: &str, _host: &str) -> (String, Vec<u8>) {
        proxy_get_url(&forwarder.child_url(), target, &basic(forwarder))
    }

    fn assert_407(head: &str) {
        assert!(head.starts_with("HTTP/1.1 407"), "{head}");
        assert!(
            head.to_ascii_lowercase()
                .contains("proxy-authenticate: basic realm=\"hapx-session\""),
            "{head}"
        );
    }

    #[test]
    fn missing_credentials_get_407_without_connecting_upstream() {
        let proxy = TestProxy::start(Mode::Http, None, expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "");
        let mut stream = open(&forwarder);
        write_request(
            &mut stream,
            "GET http://target.example/resource HTTP/1.1\r\nHost: target.example\r\nConnection: close\r\n\r\n",
        );
        let (head, _) = read_response(&mut stream);
        assert_407(&head);
        assert_eq!(proxy.connections(), 0);
        assert_eq!(proxy.requests().len(), 0);
    }

    #[test]
    fn malformed_wrong_duplicate_and_stale_credentials_are_rejected() {
        let proxy = TestProxy::start(Mode::Http, None, expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "");
        let other = start_forwarder(
            &TestProxy::start(Mode::Http, None, expected()),
            domain_credentials("sample-secret"),
            "",
        );
        let cases = [
            "Basic !!!not-base64!!!".to_owned(),
            "Bearer token".to_owned(),
            format!(
                "Basic {}",
                BASE64.encode(format!("{}:wrong", LOCAL_PROXY_USER))
            ),
            format!("Basic {}", BASE64.encode("hapx:{}".replace("{}", "short"))),
            basic(&other),
            format!("{} extra", basic(&forwarder)),
        ];
        for value in cases {
            let mut stream = open(&forwarder);
            write_request(
                &mut stream,
                &format!(
                    "GET http://target.example/resource HTTP/1.1\r\nHost: target.example\r\nProxy-Authorization: {value}\r\nConnection: close\r\n\r\n"
                ),
            );
            let (head, _) = read_response(&mut stream);
            assert_407(&head);
        }
        // Two credentials on one request are ambiguous and never accepted.
        let mut stream = open(&forwarder);
        write_request(
            &mut stream,
            &format!(
                "GET http://target.example/resource HTTP/1.1\r\nHost: target.example\r\nProxy-Authorization: {}\r\nProxy-Authorization: {}\r\nConnection: close\r\n\r\n",
                basic(&forwarder),
                basic(&forwarder)
            ),
        );
        let (head, _) = read_response(&mut stream);
        assert_407(&head);
        assert_eq!(proxy.connections(), 0);
        assert_eq!(proxy.requests().len(), 0);
    }

    #[test]
    fn temporary_passwords_are_per_forwarder_and_never_anonymous() {
        let first_proxy = TestProxy::start(Mode::Http, None, expected());
        let second_proxy = TestProxy::start(Mode::Http, None, expected());
        let first = start_forwarder(&first_proxy, domain_credentials("sample-secret"), "");
        let second = start_forwarder(&second_proxy, domain_credentials("sample-secret"), "");
        assert_ne!(child_url(&first).password(), child_url(&second).password());
        assert_eq!(child_url(&first).username(), "hapx");
        assert_eq!(
            child_url(&first).password().unwrap().len(),
            PASSWORD_BYTES * 2
        );
        assert!(!first.url().contains('@'), "{}", first.url());
    }

    #[test]
    fn a_failed_random_source_starts_no_forwarder() {
        let error = generate_password(&mut |_| Err(getrandom::Error::UNSUPPORTED)).unwrap_err();
        assert!(format!("{error:#}").contains("random source failed"));
    }

    #[test]
    fn a_bind_conflict_is_a_startup_error() {
        let occupied = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = occupied.local_addr().unwrap();
        let error = NtlmForwarder::start_at(
            &address.to_string(),
            UpstreamProxy::new("127.0.0.1:1".to_owned()),
            domain_credentials("sample-secret"),
            BypassList::default(),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("failed to start"),
            "{error:#}"
        );
    }

    #[test]
    fn dropping_the_forwarder_stops_the_listener() {
        let proxy = TestProxy::start(Mode::Http, None, expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "");
        let address = format!(
            "127.0.0.1:{}",
            child_url(&forwarder).port().expect("an ephemeral port")
        );
        drop(forwarder);
        assert!(TcpStream::connect(address).is_err());
    }

    #[test]
    fn http_requests_authenticate_through_the_loopback_forwarder() {
        let proxy = TestProxy::start(Mode::Http, None, expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "");
        let (head, body) = proxy_get(
            &forwarder,
            "http://target.example/resource",
            "target.example",
        );
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(body, b"proxied");
        let requests = proxy.requests();
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].target, "http://target.example/resource");
        assert_eq!(requests[0].authorization, None);
        assert!(
            requests[1]
                .authorization
                .as_deref()
                .unwrap()
                .starts_with("NTLM ")
        );
        assert!(
            requests[2]
                .authorization
                .as_deref()
                .unwrap()
                .starts_with("NTLM ")
        );
        assert_eq!(proxy.authentications(), 1);
        // The temporary Basic credential is for the loopback hop only.
        for request in &requests {
            if let Some(authorization) = &request.authorization {
                assert!(!authorization.starts_with("Basic "), "{authorization}");
                assert!(!authorization.contains(child_url(&forwarder).password().unwrap()));
            }
        }
    }

    #[test]
    fn keep_alive_reuses_the_authenticated_upstream_connection() {
        let proxy = TestProxy::start(Mode::Http, None, expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "");
        let mut stream = open(&forwarder);
        for path in ["/one", "/two"] {
            write_request(
                &mut stream,
                &format!(
                    "GET http://target.example{path} HTTP/1.1\r\nHost: target.example\r\nProxy-Authorization: {}\r\n\r\n",
                    basic(&forwarder)
                ),
            );
            let (head, body) = read_response(&mut stream);
            assert!(head.starts_with("HTTP/1.1 200"), "{head}");
            assert_eq!(body, b"proxied");
        }
        assert_eq!(proxy.connections(), 1);
        assert_eq!(proxy.authentications(), 1);
        assert_eq!(proxy.requests().len(), 4, "{:?}", proxy.requests());
        assert_eq!(proxy.requests()[3].authorization, None);
    }

    #[test]
    fn a_new_downstream_connection_handshakes_again() {
        let proxy = TestProxy::start(Mode::Http, None, expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "");
        for _ in 0..2 {
            let (head, _) = proxy_get(&forwarder, "http://target.example/a", "target.example");
            assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        }
        assert_eq!(proxy.connections(), 2);
        assert_eq!(proxy.authentications(), 2);
    }

    #[test]
    fn a_unicode_domain_password_authenticates() {
        let expected = Expected {
            user: "proxy-user",
            domain: "CORP",
            password: "sample-password",
        };
        let proxy = TestProxy::start(Mode::Http, None, expected);
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-password"), "");
        let (head, _) = proxy_get(&forwarder, "http://target.example/a", "target.example");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(proxy.authentications(), 1);
    }

    #[test]
    fn chunked_request_bodies_are_forwarded_as_http() {
        let proxy = TestProxy::start(Mode::Http, None, expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "");
        let mut stream = open(&forwarder);
        write_request(
            &mut stream,
            &format!(
                "POST http://target.example/upload HTTP/1.1\r\nHost: target.example\r\nProxy-Authorization: {}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
                basic(&forwarder)
            ),
        );
        let (head, _) = read_response(&mut stream);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let requests = proxy.requests();
        let forwarded = requests.last().expect("the forwarded request");
        assert_eq!(forwarded.method, "POST");
        assert_eq!(forwarded.body, b"hello world");
    }

    #[test]
    fn an_oversized_request_body_is_refused_without_reaching_the_proxy() {
        let proxy = TestProxy::start(Mode::Http, None, expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "");
        let mut stream = open(&forwarder);
        write_request(
            &mut stream,
            &format!(
                "POST http://target.example/upload HTTP/1.1\r\nHost: target.example\r\nProxy-Authorization: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                basic(&forwarder),
                MAX_BODY_BYTES + 1
            ),
        );
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let (head, _) = read_response(&mut stream);
        assert!(head.starts_with("HTTP/1.1 413"), "{head}");
        assert_eq!(proxy.requests().len(), 0);
    }

    #[test]
    fn https_connect_reaches_the_target_through_the_forwarder() {
        let target = EchoTarget::start();
        let proxy = TestProxy::start(Mode::Connect, Some(target.address), expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "");
        let mut stream = open(&forwarder);
        write_request(
            &mut stream,
            &format!(
                "CONNECT {} HTTP/1.1\r\nHost: {}\r\nProxy-Authorization: {}\r\n\r\n",
                target.address,
                target.address,
                basic(&forwarder)
            ),
        );
        let (head, _) = read_response(&mut stream);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        stream.write_all(b"ping").unwrap();
        let mut pong = [0u8; 4];
        stream.read_exact(&mut pong).unwrap();
        assert_eq!(&pong, b"pong");
        assert_eq!(target.hits(), 1);
        assert_eq!(proxy.target_hits(), 1);
    }

    #[test]
    fn tunnel_bytes_that_share_the_connect_200_packet_are_preserved() {
        let proxy = TestProxy::start(Mode::ConnectEarly, None, expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "");
        let mut stream = open(&forwarder);
        write_request(
            &mut stream,
            &format!(
                "CONNECT target.example:443 HTTP/1.1\r\nHost: target.example:443\r\nProxy-Authorization: {}\r\n\r\n",
                basic(&forwarder)
            ),
        );
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 128];
        while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = stream.read(&mut chunk).unwrap();
            assert!(read > 0);
            buffer.extend_from_slice(&chunk[..read]);
        }
        let end = buffer
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap()
            + 4;
        let mut rest = buffer[end..].to_vec();
        while rest.len() < 4 {
            let read = stream.read(&mut chunk).unwrap();
            assert!(read > 0);
            rest.extend_from_slice(&chunk[..read]);
        }
        assert_eq!(&rest[..4], b"pong");
    }

    #[test]
    fn unauthenticated_connect_is_rejected_before_the_proxy() {
        let proxy = TestProxy::start(Mode::ConnectEarly, None, expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "");
        let mut stream = open(&forwarder);
        write_request(
            &mut stream,
            "CONNECT target.example:443 HTTP/1.1\r\nHost: target.example:443\r\n\r\n",
        );
        let (head, _) = read_response(&mut stream);
        assert_407(&head);
        assert_eq!(proxy.connections(), 0);
    }

    #[test]
    fn bypassed_hosts_are_dialled_directly_without_the_proxy() {
        let origin = HttpOrigin::start("origin");
        let proxy = TestProxy::start(Mode::Http, None, expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "127.0.0.1");
        let mut stream = open(&forwarder);
        write_request(
            &mut stream,
            &format!(
                "GET http://{}/page HTTP/1.1\r\nHost: {}\r\nProxy-Authorization: {}\r\nConnection: close\r\n\r\n",
                origin.address,
                origin.address,
                basic(&forwarder)
            ),
        );
        let (head, body) = read_response(&mut stream);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(body, b"origin");
        assert_eq!(origin.hits(), 1);
        assert_eq!(proxy.connections(), 0);
    }

    #[test]
    fn bypassed_connect_tunnels_directly_without_the_proxy() {
        let target = EchoTarget::start();
        let proxy = TestProxy::start(Mode::Http, None, expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "127.0.0.1");
        let mut stream = open(&forwarder);
        write_request(
            &mut stream,
            &format!(
                "CONNECT {} HTTP/1.1\r\nHost: {}\r\nProxy-Authorization: {}\r\n\r\n",
                target.address,
                target.address,
                basic(&forwarder)
            ),
        );
        let (head, _) = read_response(&mut stream);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        stream.write_all(b"ping").unwrap();
        let mut pong = [0u8; 4];
        stream.read_exact(&mut pong).unwrap();
        assert_eq!(&pong, b"pong");
        assert_eq!(proxy.connections(), 0);
    }

    #[test]
    fn wrong_ntlm_credentials_are_reported_as_502_and_never_dialled_directly() {
        let proxy = TestProxy::start(Mode::Http, None, expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("wrong"), "");
        let (head, _) = proxy_get(&forwarder, "http://target.example/a", "target.example");
        assert!(head.starts_with("HTTP/1.1 502"), "{head}");
        assert!(
            !head.to_ascii_lowercase().contains("proxy-authenticate"),
            "{head}"
        );
        assert_eq!(proxy.authentications(), 0);
        assert_eq!(proxy.target_hits(), 0);
    }

    #[test]
    fn a_basic_only_proxy_is_refused_instead_of_falling_back() {
        let proxy = TestProxy::start(Mode::BasicOnly, None, expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "");
        let (head, _) = proxy_get(&forwarder, "http://target.example/a", "target.example");
        assert!(head.starts_with("HTTP/1.1 502"), "{head}");
    }

    #[test]
    fn an_unreachable_proxy_returns_502_instead_of_connecting_directly() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let forwarder = NtlmForwarder::start(
            UpstreamProxy::new(address.to_string()),
            domain_credentials("sample-secret"),
            BypassList::default(),
        )
        .unwrap();
        let (head, _) = proxy_get(&forwarder, "http://target.example/a", "target.example");
        assert!(head.starts_with("HTTP/1.1 502"), "{head}");
    }

    #[test]
    fn an_ntlmv1_only_challenge_is_refused() {
        // A Type 2 message with an empty target-info buffer cannot be answered
        // with NTLMv2; the session must reject it instead of downgrading.
        let mut challenge = challenge_message([0x11; 8], &[]);
        challenge[40..48].fill(0);
        let error = NtlmSession::new(&domain_credentials("sample-secret"), "HTTP/proxy")
            .unwrap()
            .authenticate(&challenge)
            .unwrap_err();
        assert!(format!("{error:#}").contains("NTLMv1"), "{error:#}");
    }

    #[test]
    fn concurrent_forwarders_never_share_temporary_credentials() {
        let first_proxy = TestProxy::start(Mode::Http, None, expected());
        let second_proxy = TestProxy::start(Mode::Http, None, expected());
        let first = start_forwarder(&first_proxy, domain_credentials("sample-secret"), "");
        let second = start_forwarder(&second_proxy, domain_credentials("sample-secret"), "");
        let first_url = first.child_url();
        let second_url = second.child_url();
        assert_ne!(first_url, second_url);
        let handles = [first_url.clone(), second_url.clone()].map(|url| {
            let auth = basic_from_url(&url);
            thread::spawn(move || proxy_get_url(&url, "http://target.example/a", &auth))
        });
        for handle in handles {
            let (head, body) = handle.join().expect("a forwarder thread");
            assert!(
                head.starts_with("HTTP/1.1 200"),
                "{head} {}",
                String::from_utf8_lossy(&body)
            );
            assert_eq!(body, b"proxied");
        }
        // A credential from one invocation cannot borrow another forwarder.
        let stale = basic_from_url(&first_url);
        let (head, _) = proxy_get_url(&second_url, "http://target.example/b", &stale);
        assert_407(&head);
    }

    /// A server-side `sspi` acceptor: the same library, used as an independent
    /// enforcement point for Type 3 and the MIC.
    struct SspiServer {
        ntlm: sspi::Ntlm,
        handle: Option<sspi::AuthIdentityBuffers>,
    }

    impl SspiServer {
        fn new(expected: &Expected) -> Self {
            use sspi::Sspi as _;
            let username = sspi::Username::new(expected.user, Some(expected.domain)).unwrap();
            let identity = sspi::AuthIdentity {
                username,
                password: expected.password.to_owned().into(),
            };
            let mut ntlm = sspi::Ntlm::new();
            let acquired = ntlm
                .acquire_credentials_handle()
                .with_credential_use(sspi::CredentialUse::Inbound)
                .with_auth_data(&identity)
                .execute(&mut ntlm)
                .unwrap();
            Self {
                ntlm,
                handle: acquired.credentials_handle,
            }
        }

        fn step(&mut self, token: &[u8]) -> Result<Vec<u8>, sspi::Error> {
            use sspi::Sspi as _;
            let mut input = vec![sspi::SecurityBuffer::new(
                token.to_vec(),
                sspi::BufferType::Token,
            )];
            let mut output = vec![sspi::SecurityBuffer::new(
                Vec::new(),
                sspi::BufferType::Token,
            )];
            let builder = self
                .ntlm
                .accept_security_context()
                .with_credentials_handle(&mut self.handle)
                .with_context_requirements(sspi::ServerRequestFlags::ALLOCATE_MEMORY)
                .with_target_data_representation(sspi::DataRepresentation::Native)
                .with_input(&mut input)
                .with_output(&mut output);
            let result = sspi::SspiImpl::accept_security_context_impl(&mut self.ntlm, builder)?
                .resolve_to_result()?;
            if [
                sspi::SecurityStatus::CompleteAndContinue,
                sspi::SecurityStatus::CompleteNeeded,
            ]
            .contains(&result.status)
            {
                self.ntlm.complete_auth_token(&mut output)?;
            }
            Ok(output[0].buffer.clone())
        }
    }

    fn client_messages(server: &mut SspiServer) -> (Vec<u8>, Vec<u8>) {
        let mut session =
            NtlmSession::new(&domain_credentials("sample-secret"), "HTTP/proxy").unwrap();
        let type1 = BASE64.decode(session.negotiate().unwrap()).unwrap();
        let type2 = server.step(&type1).unwrap();
        let type3 = BASE64
            .decode(session.authenticate(&type2).unwrap())
            .unwrap();
        (type2, type3)
    }

    #[test]
    fn the_sspi_server_accepts_the_handshake_and_rejects_a_tampered_mic() {
        let expected = expected();
        let mut server = SspiServer::new(&expected);
        let (_, type3) = client_messages(&mut server);
        let result = server.step(&type3);
        assert!(result.is_ok(), "{result:?}");

        let mut server = SspiServer::new(&expected);
        let (_, type3) = client_messages(&mut server);
        let mut tampered = type3;
        tampered[72] ^= 0xff;
        assert!(server.step(&tampered).is_err());
    }

    struct TlsTarget {
        address: SocketAddr,
        hits: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl TlsTarget {
        fn start(config: Arc<rustls::ServerConfig>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_hits = Arc::clone(&hits);
            let thread_stop = Arc::clone(&stop);
            let thread_config = Arc::clone(&config);
            let thread = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !thread_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            thread_hits.fetch_add(1, Ordering::SeqCst);
                            stream.set_nonblocking(false).unwrap();
                            stream
                                .set_read_timeout(Some(Duration::from_secs(5)))
                                .unwrap();
                            let connection =
                                rustls::ServerConnection::new(Arc::clone(&thread_config)).unwrap();
                            let mut tls = rustls::StreamOwned::new(connection, stream);
                            let mut ping = [0u8; 4];
                            if tls.read_exact(&mut ping).is_ok() {
                                let _ = tls.write_all(b"pong");
                                let _ = tls.flush();
                            }
                            return;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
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

        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }
    }

    impl Drop for TlsTarget {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn test_tls_configs() -> (Arc<rustls::ServerConfig>, rustls::ClientConfig) {
        use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let certificate = certified.cert.der().clone();
        let key = PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key.into())
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from(certificate.to_vec()))
            .unwrap();
        let client = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (Arc::new(server), client)
    }

    #[test]
    fn https_connect_carries_a_real_tls_handshake() {
        use rustls::pki_types::ServerName;
        let (server_config, client_config) = test_tls_configs();
        let target = TlsTarget::start(server_config);
        let proxy = TestProxy::start(Mode::Connect, Some(target.address), expected());
        let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "");
        let mut stream = open(&forwarder);
        write_request(
            &mut stream,
            &format!(
                "CONNECT {} HTTP/1.1\r\nHost: {}\r\nProxy-Authorization: {}\r\n\r\n",
                target.address,
                target.address,
                basic(&forwarder)
            ),
        );
        let (head, _) = read_response(&mut stream);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let connection = rustls::ClientConnection::new(
            Arc::new(client_config),
            ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        let mut tls = rustls::StreamOwned::new(connection, stream);
        tls.write_all(b"ping").unwrap();
        tls.flush().unwrap();
        let mut pong = [0u8; 4];
        tls.read_exact(&mut pong).unwrap();
        assert_eq!(&pong, b"pong");
        assert_eq!(target.hits(), 1);
        assert_eq!(proxy.target_hits(), 1);
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn ntlm_plan(proxy: &TestProxy) -> ProxyPlan {
        let args = ProxyArgs {
            proxy: Some(format!("http://{}", proxy.address)),
            proxy_auth: Some(ProxyAuthChoice::Ntlm),
            proxy_user: Some("proxy-user".to_owned()),
            proxy_password: Some("sample-secret".to_owned()),
            proxy_domain: Some("CORP".to_owned()),
            ..ProxyArgs::default()
        };
        ProxyConfig::resolve(&args, &no_env)
            .unwrap()
            .activate()
            .unwrap()
    }

    #[test]
    fn upstream_close_reconnects_and_rehandshakes() {
        for mode in [Mode::HttpClose, Mode::HttpCloseSilent] {
            let proxy = TestProxy::start(mode, None, expected());
            let forwarder = start_forwarder(&proxy, domain_credentials("sample-secret"), "");
            let mut stream = open(&forwarder);
            for path in ["/one", "/two"] {
                write_request(
                    &mut stream,
                    &format!(
                        "GET http://target.example{path} HTTP/1.1\r\nHost: target.example\r\nProxy-Authorization: {}\r\n\r\n",
                        basic(&forwarder)
                    ),
                );
                let (head, body) = read_response(&mut stream);
                assert!(head.starts_with("HTTP/1.1 200"), "{head}");
                assert_eq!(body, b"proxied");
            }
            assert_eq!(proxy.connections(), 2, "{mode:?}");
            assert_eq!(proxy.authentications(), 2, "{mode:?}");
        }
    }

    #[test]
    fn hapx_http_client_reaches_the_ntlm_forwarder_for_http_and_connect() {
        let http_proxy = TestProxy::start(Mode::Http, None, expected());
        let client = HttpClient::new(ntlm_plan(&http_proxy));
        assert_eq!(
            client
                .fetch_text("http://target.example/resource", false)
                .unwrap(),
            "proxied"
        );
        assert_eq!(http_proxy.authentications(), 1);
        for request in http_proxy.requests() {
            if let Some(authorization) = request.authorization {
                assert!(!authorization.starts_with("Basic "), "{authorization}");
            }
        }

        // A CONNECT reaches the forwarder through the same HttpClient path; the
        // plain "pong" that follows the mocked 200 is not valid TLS, so the
        // fetch fails after the proxy handshake rather than at local auth.
        let connect_proxy = TestProxy::start(Mode::ConnectEarly, None, expected());
        let client = HttpClient::new(ntlm_plan(&connect_proxy));
        let error = client
            .fetch_text("https://target.example/resource", false)
            .unwrap_err();
        assert_eq!(connect_proxy.authentications(), 1);
        assert!(
            connect_proxy
                .requests()
                .iter()
                .any(|request| request.method == "CONNECT")
        );
        assert!(!format!("{error:#}").contains("407"), "{error:#}");
    }
}
