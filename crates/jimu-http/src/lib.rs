//! Reqwest/rustls streaming `HttpTransport` implementation for native Rust hosts.

use bytes::Bytes;
use futures_core::Stream;
use jimu_ai::{
    BoxFuture, ByteStream, CancelToken, CancelledFuture, HttpRequest, HttpStreamResponse,
    HttpTransport, TransportError,
};
use reqwest::header::{HeaderName, HeaderValue};
use std::error::Error;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const TRUNCATED_SUFFIX: &str = "...[truncated]";
const MANUAL_REDIRECT_HEADER: &str = "x-no-redirect";
const RESOLVE_ADDRS_HEADER: &str = "x-resolve-addrs";

/// An explicit proxy policy. Empty fields disable automatic system and environment proxies.
#[derive(Clone, Default)]
pub struct ProxyConfig {
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub all_proxy: Option<String>,
    pub no_proxy: Option<String>,
}

impl ProxyConfig {
    fn apply(
        &self,
        mut builder: reqwest::ClientBuilder,
    ) -> Result<reqwest::ClientBuilder, reqwest::Error> {
        builder = builder.no_proxy();
        let exclusions = self
            .no_proxy
            .as_deref()
            .and_then(reqwest::NoProxy::from_string);
        for proxy in [
            self.http_proxy.as_ref().map(reqwest::Proxy::http),
            self.https_proxy.as_ref().map(reqwest::Proxy::https),
            self.all_proxy.as_ref().map(reqwest::Proxy::all),
        ]
        .into_iter()
        .flatten()
        {
            builder = builder.proxy(proxy?.no_proxy(exclusions.clone()));
        }
        Ok(builder)
    }
}

fn has_proxy_env() -> bool {
    [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .iter()
    .any(|key| std::env::var_os(key).is_some_and(|val| !val.is_empty()))
}

fn parse_resolve_addrs(headers: &[(String, String)]) -> Vec<SocketAddr> {
    let mut addrs = Vec::new();
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case(RESOLVE_ADDRS_HEADER) {
            continue;
        }
        for raw in value.split(',') {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(addr) = trimmed.parse::<SocketAddr>() {
                addrs.push(addr);
            } else {
                return Vec::new();
            }
        }
    }
    addrs
}

fn domain_host_for_pinning(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if unbracketed.parse::<IpAddr>().is_ok() {
        return None;
    }
    Some(host.to_string())
}

fn decode_capped_utf8(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(err) if err.error_len().is_none() => {
            String::from_utf8_lossy(&bytes[..err.valid_up_to()]).into_owned()
        }
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Native HTTP streaming transport backed by `reqwest` + `rustls` with no disk cache.
#[derive(Clone)]
pub struct ReqwestTransport {
    client: reqwest::Client,
    proxy: Option<ProxyConfig>,
    manual: Option<Arc<OnceLock<Result<reqwest::Client, String>>>>,
}

impl ReqwestTransport {
    /// Use native and public WebPKI roots, system proxies, and same-origin redirects.
    /// Requests carrying `x-no-redirect` receive the redirect response directly.
    pub fn new() -> Result<Self, reqwest::Error> {
        Self::build(None)
    }

    pub fn with_proxy_config(proxy: ProxyConfig) -> Result<Self, reqwest::Error> {
        Self::build(Some(proxy))
    }

    fn build(proxy: Option<ProxyConfig>) -> Result<Self, reqwest::Error> {
        let policy = || {
            reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 10 {
                    return attempt.error("too many redirects");
                }
                if let Some(first) = attempt.previous().first() {
                    let next = attempt.url();
                    let same_origin = first.scheme() == next.scheme()
                        && first.host_str() == next.host_str()
                        && first.port_or_known_default() == next.port_or_known_default();
                    if !same_origin {
                        return attempt
                            .error("cross-origin redirect refused for credential safety");
                    }
                }
                attempt.follow()
            })
        };
        let client = build_client(proxy.as_ref(), || {
            reqwest::Client::builder().redirect(policy())
        })?;
        Ok(Self {
            client,
            proxy,
            manual: Some(Arc::new(OnceLock::new())),
        })
    }

    /// Wrap a pre-configured `reqwest::Client`. For manual redirect requests,
    /// configure the supplied client with `reqwest::redirect::Policy::none()`.
    pub fn from_client(client: reqwest::Client) -> Self {
        Self {
            client,
            proxy: None,
            manual: None,
        }
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }
}

impl std::fmt::Debug for ReqwestTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReqwestTransport").finish_non_exhaustive()
    }
}

fn build_client(
    proxy: Option<&ProxyConfig>,
    builder: impl Fn() -> reqwest::ClientBuilder,
) -> Result<reqwest::Client, reqwest::Error> {
    let configured = || match proxy {
        Some(config) => config.apply(builder()),
        None => Ok(builder()),
    };
    configured()?
        .build()
        .or_else(|_| configured()?.tls_built_in_native_certs(false).build())
}

fn model_trace_active() -> bool {
    tracing::Span::current().metadata().is_some_and(|meta| {
        meta.target() == "jimu::model_network" && meta.name() == "model_request"
    })
}

fn trace_http_error(stage: &'static str, start: Instant, err: &reqwest::Error) {
    // Error Display/Debug can include URLs or upstream data. Only inspect typed causes.
    let mut source = err.source();
    let mut io = None;
    while let Some(cause) = source {
        if let Some(cause) = cause.downcast_ref::<std::io::Error>() {
            io = Some(cause);
        }
        source = cause.source();
    }
    tracing::info!(target: "jimu::model_network", stage, elapsed_ms = start.elapsed().as_millis() as u64,
        connect = err.is_connect(), timeout = err.is_timeout(), body = err.is_body(),
        io_kind = ?io.map(std::io::Error::kind), os_error = ?io.and_then(std::io::Error::raw_os_error));
}

fn upstream_request_id(headers: &reqwest::header::HeaderMap) -> Option<&str> {
    ["x-request-id", "openai-request-id", "cf-ray"]
        .into_iter()
        .find_map(|name| {
            let value = headers.get(name)?.to_str().ok()?;
            (!value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':')))
            .then_some(value)
        })
}

fn trace_first_chunk(start: &mut Option<Instant>, bytes: &Bytes, error_body: bool) {
    if !bytes.is_empty()
        && let Some(start) = start.take()
    {
        tracing::info!(target: "jimu::model_network", stage = "http_first_chunk",
            elapsed_ms = start.elapsed().as_millis() as u64, bytes = bytes.len(), error_body);
    }
}

struct CancellableByteStream {
    inner: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
    cancel: CancelToken,
    cancel_fut: Pin<Box<CancelledFuture>>,
    terminated: bool,
    trace_start: Option<Instant>,
    first_chunk: Option<Instant>,
}

impl Stream for CancellableByteStream {
    type Item = Result<Bytes, TransportError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.terminated {
            return Poll::Ready(None);
        }
        if self.cancel.is_cancelled() || self.cancel_fut.as_mut().poll(cx).is_ready() {
            self.terminated = true;
            return Poll::Ready(Some(Err(TransportError::Aborted)));
        }

        let this = self.as_mut().get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(bytes))) => {
                trace_first_chunk(&mut this.first_chunk, &bytes, false);
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(Some(Err(err))) => {
                this.terminated = true;
                if let Some(start) = this.trace_start {
                    trace_http_error("http_body_error", start, &err);
                }
                let mapped = if err.is_timeout() {
                    TransportError::Timeout
                } else {
                    TransportError::Network(err.to_string())
                };
                Poll::Ready(Some(Err(mapped)))
            }
            Poll::Ready(None) => {
                this.terminated = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl HttpTransport for ReqwestTransport {
    fn send(
        &self,
        request: HttpRequest,
        cancel: CancelToken,
    ) -> BoxFuture<'_, Result<HttpStreamResponse, TransportError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(TransportError::Aborted);
            }

            let method = reqwest::Method::from_bytes(request.method.as_bytes())
                .map_err(|e| TransportError::Network(format!("invalid HTTP method: {e}")))?;

            let manual = request
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(MANUAL_REDIRECT_HEADER));
            let resolve_addrs = parse_resolve_addrs(&request.headers);
            let pinned_client =
                if !resolve_addrs.is_empty() && (self.proxy.is_some() || !has_proxy_env()) {
                    if let Some(host) = domain_host_for_pinning(&request.url) {
                        Some(
                            build_client(self.proxy.as_ref(), || {
                                reqwest::Client::builder()
                                    .redirect(reqwest::redirect::Policy::none())
                                    .resolve_to_addrs(&host, &resolve_addrs)
                            })
                            .map_err(|e| TransportError::Network(e.to_string()))?,
                        )
                    } else {
                        None
                    }
                } else {
                    None
                };
            let client = if let Some(pinned) = pinned_client.as_ref() {
                pinned
            } else {
                match (&self.manual, manual) {
                    (Some(client), true) => client
                        .get_or_init(|| {
                            build_client(self.proxy.as_ref(), || {
                                reqwest::Client::builder()
                                    .redirect(reqwest::redirect::Policy::none())
                            })
                            .map_err(|e| e.to_string())
                        })
                        .as_ref()
                        .map_err(|e| TransportError::Network(e.clone()))?,
                    _ => &self.client,
                }
            };
            let mut builder = client.request(method, &request.url);
            if let Some(timeout_ms) = request.timeout_ms {
                builder = builder.timeout(Duration::from_millis(timeout_ms));
            }
            for (name, value) in &request.headers {
                if name.eq_ignore_ascii_case(MANUAL_REDIRECT_HEADER)
                    || name.eq_ignore_ascii_case(RESOLVE_ADDRS_HEADER)
                {
                    continue;
                }
                let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|e| {
                    TransportError::Network(format!("invalid header name `{name}`: {e}"))
                })?;
                let header_value = HeaderValue::from_str(value).map_err(|e| {
                    TransportError::Network(format!("invalid header value for `{name}`: {e}"))
                })?;
                builder = builder.header(header_name, header_value);
            }
            if !request.body.is_empty() {
                builder = builder.body(request.body);
            }

            let trace_start = model_trace_active().then(Instant::now);
            if trace_start.is_some() {
                tracing::info!(target: "jimu::model_network", stage = "http_request_start",
                    request_timeout_ms = ?request.timeout_ms);
            }
            let response = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(TransportError::Aborted),
                res = builder.send() => res.map_err(|err| {
                    if let Some(start) = trace_start {
                        trace_http_error("http_send_error", start, &err);
                    }
                    if err.is_timeout() {
                        TransportError::Timeout
                    } else {
                        TransportError::Network(err.to_string())
                    }
                })?,
            };

            let status = response.status().as_u16();
            if let Some(start) = trace_start {
                tracing::info!(target: "jimu::model_network", stage = "http_headers", status,
                    elapsed_ms = start.elapsed().as_millis() as u64,
                    upstream_id = ?upstream_request_id(response.headers()));
            }
            let mut first_chunk = trace_start;
            let headers: Vec<(String, String)> = response
                .headers()
                .iter()
                .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
                .collect();

            let redirect = manual && matches!(status, 301 | 302 | 303 | 307 | 308);
            if !(response.status().is_success() || redirect) {
                let mut response = response;
                let mut buf = Vec::new();
                let mut truncated = false;
                loop {
                    let next = tokio::select! {
                        biased;
                        () = cancel.cancelled() => return Err(TransportError::Aborted),
                        res = response.chunk() => res,
                    };
                    match next {
                        Ok(Some(chunk)) => {
                            trace_first_chunk(&mut first_chunk, &chunk, true);
                            let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
                            if chunk.len() > remaining {
                                buf.extend_from_slice(&chunk[..remaining]);
                                truncated = true;
                                break;
                            }
                            buf.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(err) => {
                            if let Some(start) = trace_start {
                                trace_http_error("http_error_body_read_error", start, &err);
                            }
                            break;
                        }
                    }
                }
                let mut body = decode_capped_utf8(&buf);
                if truncated {
                    body.push_str(TRUNCATED_SUFFIX);
                }
                return Err(TransportError::HttpStatus {
                    status,
                    headers,
                    body,
                });
            }

            let cancel_fut = Box::pin(cancel.cancelled());
            let body: ByteStream = Box::pin(CancellableByteStream {
                inner: Box::pin(response.bytes_stream()),
                cancel,
                cancel_fut,
                terminated: false,
                trace_start,
                first_chunk,
            });

            Ok(HttpStreamResponse {
                status,
                headers,
                body,
            })
        })
    }
}
