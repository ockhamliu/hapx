// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! hapx's own HTTP requests on the one proxy plan.
//!
//! The document commands must obey the same `CLI > HAPX_* > standard
//! environment` decision and the same `no_proxy` rules as the tools hapx
//! starts. They therefore never call a bare `ureq::get`: every request goes
//! through [`HttpClient`], which asks the activated [`ProxyPlan`](crate::proxy::ProxyPlan)
//! for a route and disables ureq's own environment detection.
//!
//! Redirects are followed here, not by ureq, because a redirect can change
//! scheme or host and must be re-routed for every hop. The hop count and the
//! total request budget are bounded; the per-hop timeout never extends the
//! overall deadline. Target URLs with userinfo are refused, so hapx cannot be
//! tricked into forwarding credentials in a redirect.
//!
//! Errors never carry a proxy URL: a proxy may contain Basic credentials, and
//! `ureq`'s transport error text is not part of hapx's contract. HTTP status
//! errors keep the `ureq::Error::Status` type so
//! [`index::fetch::is_not_found`] keeps classifying 404 bodies.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow, bail};
use url::Url;
use zeroize::Zeroize;

use crate::proxy::{ProxyPlan, ProxyRoute};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REDIRECTS: usize = 5;
const MAX_URL_LENGTH: usize = 4096;
const USER_AGENT: &str = "index/0.1";

/// A proxy-aware text client, built once per hapx process.
pub(crate) struct HttpClient {
    plan: ProxyPlan,
    direct: ureq::Agent,
    proxies: Mutex<HashMap<String, ureq::Agent>>,
}

impl HttpClient {
    pub(crate) fn new(plan: ProxyPlan) -> Self {
        Self {
            plan,
            direct: ureq::AgentBuilder::new()
                .try_proxy_from_env(false)
                .redirects(0)
                .timeout(REQUEST_TIMEOUT)
                .build(),
            proxies: Mutex::new(HashMap::new()),
        }
    }

    /// Fetch `url` and return its body as text.
    ///
    /// `verbose` prints each hop's URL to stderr, matching the toolchain's
    /// verbose command output. Nothing about the proxy is printed.
    pub(crate) fn fetch_text(&self, url: &str, verbose: bool) -> Result<String> {
        let mut current = parse_target(url)?;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        for hop in 0..=MAX_REDIRECTS {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| anyhow!("cannot fetch {current}: the request timed out"))?;
            if verbose {
                eprintln!("{current}");
            }
            let route = self.plan.route_for(
                current.scheme(),
                current.host_str().unwrap_or_default(),
                current.port_or_known_default().unwrap_or(80),
            );
            let agent = self.agent_for(&route)?;
            let mut request = agent
                .get(current.as_str())
                .timeout(remaining)
                .set("User-Agent", USER_AGENT);
            // ureq only adds proxy credentials to CONNECT. A plain HTTP proxy
            // request needs the header explicitly; HTTPS keeps it out of the
            // tunneled request because ureq has already authenticated CONNECT.
            if current.scheme() == "http"
                && let ProxyRoute::Proxy(endpoint) = &route
                && let Some(token) = endpoint.basic_authorization()
            {
                request = request.set("Proxy-Authorization", &token);
            }
            let response = request.call();
            let response = match response {
                Ok(response) => response,
                // Keep the concrete status error: content sync skips an
                // upstream 404 and must keep doing so through this client.
                Err(ureq::Error::Status(404, response)) => {
                    return Err(anyhow::Error::new(ureq::Error::Status(404, response)));
                }
                Err(ureq::Error::Status(code, _)) => {
                    bail!("cannot fetch {current}: HTTP status {code}");
                }
                Err(ureq::Error::Transport(transport)) => {
                    bail!("cannot fetch {current}: {}", transport.kind());
                }
            };
            if (300..400).contains(&response.status()) {
                if hop == MAX_REDIRECTS {
                    bail!("cannot fetch {url}: too many redirects");
                }
                let Some(location) = response.header("location") else {
                    bail!("cannot fetch {current}: the redirect has no Location header");
                };
                let next = current.join(location).map_err(|_| {
                    anyhow!("cannot fetch {current}: the redirect target is not a URL")
                })?;
                current = parse_target(next.as_str())?;
                continue;
            }
            return response
                .into_string()
                .with_context(|| format!("cannot read the body of {current}"));
        }
        unreachable!("the redirect loop returns on every path")
    }

    fn agent_for(&self, route: &ProxyRoute) -> Result<ureq::Agent> {
        match route {
            ProxyRoute::Direct => Ok(self.direct.clone()),
            ProxyRoute::Proxy(endpoint) => {
                let key = endpoint.child_url();
                let mut proxies = self
                    .proxies
                    .lock()
                    .map_err(|_| anyhow!("the proxy client cache is unavailable"))?;
                if let Some(agent) = proxies.get(&key) {
                    return Ok(agent.clone());
                }
                let agent = build_agent(&key)?;
                proxies.insert(key, agent.clone());
                Ok(agent)
            }
        }
    }
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new(ProxyPlan::default())
    }
}

impl Drop for HttpClient {
    /// The cache keys are the credential-bearing proxy URLs; clear them with
    /// the client instead of leaving the temporary password in freed memory.
    fn drop(&mut self) {
        if let Ok(mut proxies) = self.proxies.lock() {
            for (mut key, _) in std::mem::take(&mut *proxies) {
                key.zeroize();
            }
        }
    }
}

impl std::fmt::Debug for HttpClient {
    /// The plan and the cached proxy URLs can carry credentials; only the fact
    /// that a client exists is printable.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HttpClient(<redacted>)")
    }
}

fn build_agent(proxy_url: &str) -> Result<ureq::Agent> {
    let proxy = ureq::Proxy::new(proxy_url)
        .map_err(|_| anyhow!("the resolved proxy endpoint is not a valid proxy URL"))?;
    Ok(ureq::AgentBuilder::new()
        .try_proxy_from_env(false)
        .redirects(0)
        .timeout(REQUEST_TIMEOUT)
        .proxy(proxy)
        .build())
}

fn parse_target(raw: &str) -> Result<Url> {
    if raw.len() > MAX_URL_LENGTH {
        bail!("the request URL is too long");
    }
    let url = Url::parse(raw).map_err(|_| anyhow!("the request URL is not a valid URL"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("the request URL must use http or https");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("the request URL must not contain credentials");
    }
    if url.host_str().is_none() {
        bail!("the request URL has no host");
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read as _, Write as _},
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        thread::{self, JoinHandle},
    };

    use super::*;
    use crate::proxy::ProxyConfig;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn plan(cli: crate::cli::ProxyArgs, env: &dyn Fn(&str) -> Option<String>) -> ProxyPlan {
        ProxyConfig::resolve(&cli, env).unwrap().activate().unwrap()
    }

    fn http_client(plan: ProxyPlan) -> HttpClient {
        HttpClient::new(plan)
    }

    struct TestServer {
        address: std::net::SocketAddr,
        hits: Arc<AtomicUsize>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl TestServer {
        fn start(handler: impl Fn(&str) -> String + Send + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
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
                                .set_read_timeout(Some(Duration::from_secs(3)))
                                .unwrap();
                            let mut buffer = [0u8; 4096];
                            let Ok(read) = stream.read(&mut buffer) else {
                                continue;
                            };
                            let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                            let response = handler(&request);
                            let _ = stream.write_all(response.as_bytes());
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

        fn url(&self, path: &str) -> String {
            format!("http://{}{path}", self.address)
        }

        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn ok(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn direct_requests_do_not_touch_an_inherited_proxy() {
        let origin = TestServer::start(|_| ok("direct"));
        let cli = crate::cli::ProxyArgs {
            no_proxy: true,
            ..crate::cli::ProxyArgs::default()
        };
        let client = http_client(plan(cli, &no_env));
        assert_eq!(
            client.fetch_text(&origin.url("/page"), false).unwrap(),
            "direct"
        );
        assert_eq!(origin.hits(), 1);
    }

    #[test]
    fn a_redirect_to_a_bypassed_host_re_routes_the_next_hop() {
        let origin = TestServer::start(|_| ok("target"));
        let target = origin.url("/final");
        let proxy = TestServer::start(move |_| {
            format!(
                "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        });
        let cli = crate::cli::ProxyArgs {
            proxy: Some(format!("http://{}", proxy.address)),
            ..crate::cli::ProxyArgs::default()
        };
        let env = move |name: &str| match name {
            "no_proxy" => Some("127.0.0.1".to_owned()),
            _ => None,
        };
        // The CLI proxy applies, and 127.0.0.1 is bypassed; the proxy is
        // reached only for the first URL, which uses a host that is *not*
        // bypassed. Use `example.test` for the first hop through the proxy.
        let client = http_client(plan(cli, &env));
        let first = "http://example.test/page";
        assert_eq!(client.fetch_text(first, false).unwrap(), "target");
        assert_eq!(proxy.hits(), 1);
        assert_eq!(origin.hits(), 1);
    }

    #[test]
    fn a_404_keeps_the_status_error_for_the_not_found_classifier() {
        let origin = TestServer::start(|_| {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 7\r\nConnection: close\r\n\r\nmissing"
                .to_owned()
        });
        let cli = crate::cli::ProxyArgs {
            no_proxy: true,
            ..crate::cli::ProxyArgs::default()
        };
        let client = http_client(plan(cli, &no_env));
        let error = client.fetch_text(&origin.url("/gone"), false).unwrap_err();
        assert!(index::fetch::is_not_found(&error), "{error:#}");
    }

    #[test]
    fn transport_failures_do_not_echo_the_proxy_url() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let cli = crate::cli::ProxyArgs {
            proxy: Some(format!("http://hapx:sample-secret@{address}")),
            ..crate::cli::ProxyArgs::default()
        };
        let client = http_client(plan(cli, &no_env));
        let error = client
            .fetch_text("http://example.test/page", false)
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(!text.contains("sample-secret"), "{text}");
        assert!(!text.contains("hapx:"), "{text}");
    }

    #[test]
    fn redirects_are_bounded_and_reject_credentials() {
        let redirector = TestServer::start(|request| {
            let location = if request.starts_with("GET /start") {
                "http://user:secret@127.0.0.1/"
            } else {
                "/loop"
            };
            format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        });
        let cli = crate::cli::ProxyArgs {
            no_proxy: true,
            ..crate::cli::ProxyArgs::default()
        };
        let client = http_client(plan(cli, &no_env));
        let error = client
            .fetch_text(&redirector.url("/start"), false)
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("must not contain credentials"),
            "{error:#}"
        );
    }

    #[test]
    fn a_redirect_loop_stops_at_the_hop_limit() {
        let redirector = TestServer::start(|_| {
            "HTTP/1.1 302 Found\r\nLocation: /loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_owned()
        });
        let cli = crate::cli::ProxyArgs {
            no_proxy: true,
            ..crate::cli::ProxyArgs::default()
        };
        let client = http_client(plan(cli, &no_env));
        let error = client
            .fetch_text(&redirector.url("/loop"), false)
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("too many redirects"),
            "{error:#}"
        );
    }

    #[test]
    fn the_agent_never_reads_the_process_environment() {
        // A proxy in the real environment must not influence a direct plan.
        let origin = TestServer::start(|_| ok("direct"));
        let cli = crate::cli::ProxyArgs {
            no_proxy: true,
            ..crate::cli::ProxyArgs::default()
        };
        let client = http_client(plan(cli, &no_env));
        unsafe { std::env::set_var("HTTP_PROXY", "http://127.0.0.1:9") };
        let result = client.fetch_text(&origin.url("/page"), false);
        unsafe { std::env::remove_var("HTTP_PROXY") };
        assert_eq!(result.unwrap(), "direct");
    }

    #[test]
    fn target_urls_with_credentials_are_refused() {
        let cli = crate::cli::ProxyArgs {
            no_proxy: true,
            ..crate::cli::ProxyArgs::default()
        };
        let client = http_client(plan(cli, &no_env));
        let error = client
            .fetch_text("http://user:secret@127.0.0.1:1/page", false)
            .unwrap_err();
        assert!(format!("{error:#}").contains("must not contain credentials"));
    }

    #[test]
    fn an_unsupported_scheme_is_refused_before_any_request() {
        let cli = crate::cli::ProxyArgs {
            no_proxy: true,
            ..crate::cli::ProxyArgs::default()
        };
        let client = http_client(plan(cli, &no_env));
        let error = client
            .fetch_text("ftp://example.test/page", false)
            .unwrap_err();
        assert!(format!("{error:#}").contains("http or https"));
    }

    #[test]
    fn a_proxy_endpoint_is_selected_per_scheme() {
        let http_proxy = TestServer::start(|_| ok("http-through-proxy"));
        let https_proxy = TestServer::start(|_| ok("https-through-proxy"));
        let env_strings = [
            (
                "http_proxy".to_owned(),
                format!("http://{}", http_proxy.address),
            ),
            (
                "https_proxy".to_owned(),
                format!("http://{}", https_proxy.address),
            ),
        ];
        let env = move |name: &str| {
            env_strings
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        let client = http_client(plan(crate::cli::ProxyArgs::default(), &env));
        assert_eq!(
            client.fetch_text("http://example.test/a", false).unwrap(),
            "http-through-proxy"
        );
        // An HTTPS target reaches the proxy as CONNECT; this mock speaks plain
        // HTTP, so the TLS handshake fails, but the request proves which
        // endpoint the plan selected.
        let _ = client.fetch_text("https://example.test/a", false);
        assert_eq!(http_proxy.hits(), 1);
        assert_eq!(https_proxy.hits(), 1);
    }

    #[test]
    fn a_client_is_debug_redacted() {
        let cli = crate::cli::ProxyArgs {
            proxy: Some("http://hapx:secret@127.0.0.1:9".to_owned()),
            ..crate::cli::ProxyArgs::default()
        };
        let client = http_client(plan(cli, &no_env));
        let debug = format!("{client:?}");
        assert_eq!(debug, "HttpClient(<redacted>)");
        assert!(!debug.contains("secret"));
    }

    #[test]
    fn connection_failures_are_reported_without_retrying_directly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let cli = crate::cli::ProxyArgs {
            proxy: Some(format!("http://{address}")),
            ..crate::cli::ProxyArgs::default()
        };
        let client = http_client(plan(cli, &no_env));
        let error = client
            .fetch_text("http://example.test/page", false)
            .unwrap_err();
        assert!(format!("{error:#}").contains("cannot fetch"), "{error:#}");
    }
}
