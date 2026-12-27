// SPDX-License-Identifier: Apache-2.0

//! Phase 8-5-2-R2: `AiProvider` abstraction and `OpenAiCompatProvider` implementing:
//! - B-01: Single-source-of-truth HTTP request construction strictly from runtime-owned
//!   `AiPreSendPrep` and one-time `AiSendPermit`.
//! - B-03 / R2-H02: Bounded streaming DNS collection (64 raw / 16 unique) + mandatory post-approval
//!   DNS re-verification + ALL DNS paths (pre-approval, post-approval, `/v1/models`) routed through
//!   `AiProcessRuntime`'s bounded tracked DNS workers (zero detached `std::thread::spawn`).
//! - R2-H01 / R2-H03: Single-concurrency `/v1/models` under RAII `ModelsFetchLease` with separated
//!   cache/in-flight reservations (604 KiB in-flight + <= 148 KiB cache) and fixed-capacity
//!   `BoundedRecvBuffer` (zero Vec doubling reallocations).
//! - B-06: Single non-extendable `total_deadline`, shared `connect_deadline` across DNS+TCP+TLS,
//!   `first_byte_deadline`, substantial-progress-only `idle_chunk_timeout`, cancel polling, and
//!   awaited socket/task teardown.
//! - B-08: Secret-safe fixed error classification (`AiHttpErrorKind`); external HTTP error bodies
//!   and arbitrary server strings are NEVER copied into errors, Display, Debug, or logs.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use http::header::{ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, HOST};
use http::{HeaderValue, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use rustls::RootCertStore;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::ai_credentials::{CredentialError, CredentialStore, SecretString, build_bearer_header};
use crate::ai_protocol::{
    AI_MODELS_MAX_BODY_BYTES, AI_NON_STREAM_MAX_BODY_BYTES, AiProtocolError, BoundedSseParser,
    ParsedCompletion, parse_chat_completion_non_stream, parse_models_response,
};
use crate::ai_runtime::{
    AI_DNS_MAX_RAW_RECORDS, AiDnsError, AiEndpointClass, AiInvalidationReason,
    AiLiveVerificationContext, AiProcessRuntime, AiRuntimeError, ModelsApplyOutcome,
    normalize_ip_addr, verified_ip_sets_equal, verify_and_classify_dns_ips,
};
use crate::ai_settings::{AiConnectionProfile, AiScheme, AiTimeouts, NormalizedBaseUrl};

/// Fixed, secret-safe HTTP error classification (B-08).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AiHttpErrorKind {
    BadRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    RequestTimeout,
    PayloadTooLarge,
    TooManyRequests,
    ClientError,
    ServerError,
    UnexpectedStatus,
}

impl AiHttpErrorKind {
    pub const fn from_status(status: u16) -> Self {
        match status {
            400 => Self::BadRequest,
            401 => Self::Unauthorized,
            403 => Self::Forbidden,
            404 => Self::NotFound,
            408 => Self::RequestTimeout,
            413 => Self::PayloadTooLarge,
            429 => Self::TooManyRequests,
            402 | 405..=407 | 409..=412 | 414..=428 | 430..=499 => Self::ClientError,
            500..=599 => Self::ServerError,
            _ => Self::UnexpectedStatus,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::BadRequest => "bad request",
            Self::Unauthorized => "authentication failed",
            Self::Forbidden => "access forbidden",
            Self::NotFound => "endpoint or model not found",
            Self::RequestTimeout => "server request timeout",
            Self::PayloadTooLarge => "request payload too large",
            Self::TooManyRequests => "rate limit exceeded",
            Self::ClientError => "client error",
            Self::ServerError => "server error",
            Self::UnexpectedStatus => "unexpected HTTP status",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AiClientError {
    AiDisabled,
    Runtime(AiRuntimeError),
    Dns(AiDnsError),
    Credential(CredentialError),
    Invalidated(AiInvalidationReason),
    Cancelled,
    ConnectTimeout,
    FirstByteTimeout,
    IdleChunkTimeout,
    TotalTimeout,
    ConnectFailed,
    TlsFailed,
    HttpTransport,
    RedirectRefused(u16),
    CompressedResponseRefused,
    InvalidContentType,
    HttpStatus { status: u16, kind: AiHttpErrorKind },
    Protocol(AiProtocolError),
    ResponseHeadersTooLarge,
}

impl fmt::Display for AiClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AiDisabled => write!(f, "AI feature is disabled"),
            Self::Runtime(e) => write!(f, "AI runtime error: {e}"),
            Self::Dns(e) => write!(f, "DNS verification failed: {e}"),
            Self::Credential(e) => write!(f, "credential error: {e}"),
            Self::Invalidated(r) => write!(f, "request invalidated before send: {r:?}"),
            Self::Cancelled => write!(f, "AI request cancelled"),
            Self::ConnectTimeout => write!(f, "AI connection timed out"),
            Self::FirstByteTimeout => write!(f, "AI first-byte timed out"),
            Self::IdleChunkTimeout => write!(f, "AI streaming chunk idle timed out"),
            Self::TotalTimeout => write!(f, "AI total request timeout exceeded"),
            Self::ConnectFailed => write!(f, "TCP connection failed"),
            Self::TlsFailed => write!(f, "TLS handshake or certificate verification failed"),
            Self::HttpTransport => write!(f, "HTTP transport error"),
            Self::RedirectRefused(code) => {
                write!(f, "HTTP {code} redirect refused (redirects are disallowed)")
            }
            Self::CompressedResponseRefused => {
                write!(
                    f,
                    "compressed HTTP response refused (identity encoding required)"
                )
            }
            Self::InvalidContentType => write!(f, "unexpected HTTP Content-Type"),
            Self::HttpStatus { status, kind } => {
                write!(f, "HTTP {status} ({})", kind.label())
            }
            Self::Protocol(e) => write!(f, "AI protocol error: {e}"),
            Self::ResponseHeadersTooLarge => write!(f, "HTTP response headers exceed 16 KiB"),
        }
    }
}

impl std::error::Error for AiClientError {}

/// Bounded DNS resolver abstraction (B-03).
pub trait DnsResolver: Send + Sync {
    fn resolve_bounded(
        &self,
        host: &str,
        port: u16,
        max_raw: usize,
    ) -> Result<Vec<IpAddr>, AiDnsError>;
}

/// Default OS DNS resolver with strict streaming cap on raw records.
#[derive(Clone, Debug, Default)]
pub struct SystemDnsResolver;

impl DnsResolver for SystemDnsResolver {
    fn resolve_bounded(
        &self,
        host: &str,
        port: u16,
        max_raw: usize,
    ) -> Result<Vec<IpAddr>, AiDnsError> {
        use std::net::ToSocketAddrs;
        let iter = (host, port)
            .to_socket_addrs()
            .map_err(|_| AiDnsError::LookupFailed)?;
        let mut out = Vec::with_capacity(max_raw.min(AI_DNS_MAX_RAW_RECORDS));
        for sa in iter {
            if out.len() >= max_raw {
                return Err(AiDnsError::TooManyRawRecords { max: max_raw });
            }
            out.push(sa.ip());
        }
        Ok(out)
    }
}

/// Fixed-capacity receive buffer pre-allocated once to `max_bytes` so `Vec` doubling
/// reallocations and old+new buffer coexistence can NEVER occur during HTTP body reads (R2-H03).
pub(crate) struct BoundedRecvBuffer {
    buf: Vec<u8>,
    max_bytes: usize,
}

impl BoundedRecvBuffer {
    pub(crate) fn new(max_bytes: usize) -> Self {
        let mut buf = Vec::new();
        buf.reserve_exact(max_bytes);
        Self { buf, max_bytes }
    }

    pub(crate) fn extend_checked(&mut self, chunk: &[u8]) -> Result<(), AiProtocolError> {
        let next_len =
            self.buf
                .len()
                .checked_add(chunk.len())
                .ok_or(AiProtocolError::BodyTooLarge {
                    actual: usize::MAX,
                    max: self.max_bytes,
                })?;
        if next_len > self.max_bytes {
            return Err(AiProtocolError::BodyTooLarge {
                actual: next_len,
                max: self.max_bytes,
            });
        }
        // Guaranteed zero reallocation because `buf` was reserved to `max_bytes`.
        debug_assert!(self.buf.capacity() >= next_len);
        self.buf.extend_from_slice(chunk);
        Ok(())
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.buf.capacity()
    }
}

/// Optional 7-stage test stall gates (`phase-8-5-acceptance.md` §2 scenario 13).
/// Compiled ONLY under `#[cfg(any(test, feature = "gui-test"))]`, NEVER in shipping builds.
#[cfg(any(test, feature = "gui-test"))]
pub mod test_gates {
    use std::sync::Arc;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum PreSendGatePoint {
        AfterInitialReverify = 1,
        DuringCredentialFetch = 2,
        AfterCredentialFetch = 3,
        AfterConnectPrep = 4,
        BeforeFinalReverify = 5,
        BeforeAtomicConsume = 6,
        AfterAtomicConsumeBeforeWrite = 7,
        AfterLiveContextSnapshotBeforeConsume = 8,
    }

    pub type GateHook = Arc<dyn Fn(PreSendGatePoint) + Send + Sync>;

    #[derive(Clone, Default)]
    pub struct PreSendTestGates {
        hook: Option<GateHook>,
    }

    impl PreSendTestGates {
        pub fn new(hook: GateHook) -> Self {
            Self { hook: Some(hook) }
        }

        pub fn hit(&self, point: PreSendGatePoint) {
            if let Some(ref f) = self.hook {
                f(point);
            }
        }
    }
}

enum AiTransport {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for AiTransport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for AiTransport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// Provider abstraction routing ALL chat, `/v1/models`, and DNS operations through the single
/// process-wide `AiProcessRuntime` (B-01 / R2-H01 / R2-H02 / R2-H03).
pub trait AiProvider: Send + Sync {
    fn resolve_and_classify_endpoint(
        &self,
        proc_rt: &Arc<AiProcessRuntime>,
        base_url: &NormalizedBaseUrl,
        timeouts: AiTimeouts,
        cancel_flag: &AtomicBool,
    ) -> Result<(Vec<IpAddr>, AiEndpointClass), AiClientError>;

    fn execute_approved_chat_completion(
        &self,
        proc_rt: &Arc<AiProcessRuntime>,
        request_id: u64,
        live_ctx_provider: &(dyn Fn() -> AiLiveVerificationContext + Send + Sync),
        cred_store: &dyn CredentialStore,
        cancel_flag: &AtomicBool,
    ) -> Result<ParsedCompletion, AiClientError>;

    fn fetch_models_managed(
        &self,
        proc_rt: &Arc<AiProcessRuntime>,
        profile: &AiConnectionProfile,
        cred_store: &dyn CredentialStore,
    ) -> Result<ModelsApplyOutcome, AiClientError>;
}

pub struct OpenAiCompatProvider {
    dns_resolver: Arc<dyn DnsResolver>,
    #[cfg(any(test, feature = "gui-test"))]
    custom_root_certs: Option<Arc<RootCertStore>>,
    #[cfg(any(test, feature = "gui-test"))]
    test_gates: Option<test_gates::PreSendTestGates>,
    #[cfg(any(test, feature = "gui-test"))]
    override_connect_timeout_ms: Option<u64>,
    #[cfg(any(test, feature = "gui-test"))]
    override_first_byte_timeout_ms: Option<u64>,
    #[cfg(any(test, feature = "gui-test"))]
    override_idle_chunk_timeout_ms: Option<u64>,
    #[cfg(any(test, feature = "gui-test"))]
    override_total_timeout_ms: Option<u64>,
}

impl Default for OpenAiCompatProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenAiCompatProvider {
    pub fn new() -> Self {
        Self {
            dns_resolver: Arc::new(SystemDnsResolver),
            #[cfg(any(test, feature = "gui-test"))]
            custom_root_certs: None,
            #[cfg(any(test, feature = "gui-test"))]
            test_gates: None,
            #[cfg(any(test, feature = "gui-test"))]
            override_connect_timeout_ms: None,
            #[cfg(any(test, feature = "gui-test"))]
            override_first_byte_timeout_ms: None,
            #[cfg(any(test, feature = "gui-test"))]
            override_idle_chunk_timeout_ms: None,
            #[cfg(any(test, feature = "gui-test"))]
            override_total_timeout_ms: None,
        }
    }

    pub fn with_dns_resolver(mut self, resolver: Arc<dyn DnsResolver>) -> Self {
        self.dns_resolver = resolver;
        self
    }

    #[cfg(any(test, feature = "gui-test"))]
    pub fn with_test_root_certs(mut self, roots: RootCertStore) -> Self {
        self.custom_root_certs = Some(Arc::new(roots));
        self
    }

    #[cfg(any(test, feature = "gui-test"))]
    pub fn with_test_gates(mut self, gates: test_gates::PreSendTestGates) -> Self {
        self.test_gates = Some(gates);
        self
    }

    #[cfg(any(test, feature = "gui-test"))]
    pub fn with_test_timeout_overrides_ms(
        mut self,
        connect_ms: Option<u64>,
        first_byte_ms: Option<u64>,
        idle_chunk_ms: Option<u64>,
        total_ms: Option<u64>,
    ) -> Self {
        self.override_connect_timeout_ms = connect_ms;
        self.override_first_byte_timeout_ms = first_byte_ms;
        self.override_idle_chunk_timeout_ms = idle_chunk_ms;
        self.override_total_timeout_ms = total_ms;
        self
    }

    fn effective_timeouts(&self, timeouts: AiTimeouts) -> (Duration, Duration, Duration, Duration) {
        #[cfg(any(test, feature = "gui-test"))]
        {
            (
                self.override_connect_timeout_ms
                    .map_or_else(|| timeouts.connect_timeout(), Duration::from_millis),
                self.override_first_byte_timeout_ms
                    .map_or_else(|| timeouts.first_byte_timeout(), Duration::from_millis),
                self.override_idle_chunk_timeout_ms
                    .map_or_else(|| timeouts.idle_chunk_timeout(), Duration::from_millis),
                self.override_total_timeout_ms
                    .map_or_else(|| timeouts.total_timeout(), Duration::from_millis),
            )
        }
        #[cfg(not(any(test, feature = "gui-test")))]
        {
            (
                timeouts.connect_timeout(),
                timeouts.first_byte_timeout(),
                timeouts.idle_chunk_timeout(),
                timeouts.total_timeout(),
            )
        }
    }

    fn build_tls_config(&self) -> Result<Arc<rustls::ClientConfig>, AiClientError> {
        let roots = {
            #[cfg(any(test, feature = "gui-test"))]
            if let Some(ref custom) = self.custom_root_certs {
                (**custom).clone()
            } else {
                load_os_root_certs()?
            }
            #[cfg(not(any(test, feature = "gui-test")))]
            {
                load_os_root_certs()?
            }
        };

        let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|_| AiClientError::TlsFailed)?
        .with_root_certificates(roots)
        .with_no_client_auth();
        cfg.enable_early_data = false;
        Ok(Arc::new(cfg))
    }

    /// Runs bounded DNS resolution via `AiProcessRuntime`'s tracked DNS worker pool
    /// (zero detached threads, pre-reserved `AI_DNS_WORKER_RESERVE_BYTES`, held until real thread exit,
    /// R2-H02 & B-06).
    async fn resolve_with_deadline(
        &self,
        proc_rt: &Arc<AiProcessRuntime>,
        base_url: &NormalizedBaseUrl,
        connect_deadline: Instant,
        total_deadline: Instant,
        cancel_flag: &AtomicBool,
    ) -> Result<(Vec<IpAddr>, AiEndpointClass), AiClientError> {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err(AiClientError::Cancelled);
        }
        let resolver = Arc::clone(&self.dns_resolver);
        let host = base_url.host().to_owned();
        let port = base_url.port();
        let scheme = base_url.scheme();
        let (tx, mut rx) = tokio::sync::oneshot::channel();

        proc_rt
            .spawn_tracked_dns_worker(move || {
                let res = resolver.resolve_bounded(&host, port, AI_DNS_MAX_RAW_RECORDS);
                let _ = tx.send(res);
            })
            .map_err(|e| match e {
                AiRuntimeError::AiDisabled => AiClientError::AiDisabled,
                other => AiClientError::Runtime(other),
            })?;

        let raw_ips = loop {
            if cancel_flag.load(Ordering::SeqCst) {
                return Err(AiClientError::Cancelled);
            }
            let now = Instant::now();
            if now >= total_deadline {
                return Err(AiClientError::TotalTimeout);
            }
            if now >= connect_deadline {
                return Err(AiClientError::ConnectTimeout);
            }
            let wait = connect_deadline
                .min(total_deadline)
                .saturating_duration_since(now)
                .min(Duration::from_millis(25));
            match tokio::time::timeout(wait, &mut rx).await {
                Ok(Ok(Ok(ips))) => break ips,
                Ok(Ok(Err(e))) => return Err(AiClientError::Dns(e)),
                Ok(Err(_)) => return Err(AiClientError::Dns(AiDnsError::LookupFailed)),
                Err(_) => continue,
            }
        };

        verify_and_classify_dns_ips(scheme, raw_ips).map_err(AiClientError::Dns)
    }

    async fn connect_verified_http1(
        &self,
        base_url: &NormalizedBaseUrl,
        verified_ips: &[IpAddr],
        connect_deadline: Instant,
        total_deadline: Instant,
        cancel_flag: &AtomicBool,
    ) -> Result<
        (
            hyper::client::conn::http1::SendRequest<Full<Bytes>>,
            tokio::task::JoinHandle<()>,
            IpAddr,
        ),
        AiClientError,
    > {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err(AiClientError::Cancelled);
        }
        if verified_ips.is_empty() {
            return Err(AiClientError::Dns(AiDnsError::EmptyResolution));
        }

        let mut connected: Option<(TcpStream, IpAddr)> = None;

        for &ip in verified_ips {
            let addr = SocketAddr::new(ip, base_url.port());
            let mut connect_fut = Box::pin(TcpStream::connect(addr));
            let res = loop {
                if cancel_flag.load(Ordering::SeqCst) {
                    return Err(AiClientError::Cancelled);
                }
                let now = Instant::now();
                if now >= total_deadline {
                    return Err(AiClientError::TotalTimeout);
                }
                if now >= connect_deadline {
                    return Err(AiClientError::ConnectTimeout);
                }
                let wait = connect_deadline
                    .min(total_deadline)
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(25));
                if let Ok(r) = tokio::time::timeout(wait, &mut connect_fut).await {
                    break r;
                }
            };
            if let Ok(stream) = res {
                let peer = stream
                    .peer_addr()
                    .map_err(|_| AiClientError::ConnectFailed)?;
                let norm_peer = normalize_ip_addr(peer.ip());
                if !verified_ips.contains(&norm_peer) {
                    drop(stream);
                    return Err(AiClientError::Dns(AiDnsError::PeerIpNotInVerifiedSet {
                        peer: norm_peer,
                    }));
                }
                connected = Some((stream, norm_peer));
                break;
            }
        }

        let Some((tcp_stream, peer_ip)) = connected else {
            return Err(AiClientError::ConnectFailed);
        };

        let transport = match base_url.scheme() {
            AiScheme::Http => AiTransport::Plain(tcp_stream),
            AiScheme::Https => {
                let tls_cfg = self.build_tls_config()?;
                let connector = TlsConnector::from(tls_cfg);
                let server_name = ServerName::try_from(base_url.host().to_owned())
                    .map_err(|_| AiClientError::TlsFailed)?;
                let mut tls_fut = Box::pin(connector.connect(server_name, tcp_stream));
                let tls_stream = loop {
                    if cancel_flag.load(Ordering::SeqCst) {
                        return Err(AiClientError::Cancelled);
                    }
                    let now = Instant::now();
                    if now >= total_deadline {
                        return Err(AiClientError::TotalTimeout);
                    }
                    if now >= connect_deadline {
                        return Err(AiClientError::ConnectTimeout);
                    }
                    let wait = connect_deadline
                        .min(total_deadline)
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(25));
                    if let Ok(r) = tokio::time::timeout(wait, &mut tls_fut).await {
                        break r.map_err(|_| AiClientError::TlsFailed)?;
                    }
                };
                AiTransport::Tls(Box::new(tls_stream))
            }
        };

        let io = TokioIo::new(transport);
        let (sender, conn) = hyper::client::conn::http1::Builder::new()
            .max_buf_size(32 * 1024)
            .handshake(io)
            .await
            .map_err(|_| AiClientError::HttpTransport)?;

        let conn_handle = tokio::spawn(async move {
            let _ = conn.await;
        });

        Ok((sender, conn_handle, peer_ip))
    }

    #[cfg(any(test, feature = "gui-test"))]
    fn hit_gate(&self, point: test_gates::PreSendGatePoint) {
        if let Some(ref gates) = self.test_gates {
            gates.hit(point);
        }
    }
}

async fn teardown_connection(
    sender: hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    conn_handle: tokio::task::JoinHandle<()>,
) {
    drop(sender);
    conn_handle.abort();
    let _ = conn_handle.await;
}

fn load_os_root_certs() -> Result<RootCertStore, AiClientError> {
    let mut roots = RootCertStore::empty();
    let result = rustls_native_certs::load_native_certs();
    let mut loaded = 0usize;
    for cert in result.certs {
        if roots.add(cert).is_ok() {
            loaded += 1;
        }
    }
    if loaded == 0 {
        return Err(AiClientError::TlsFailed);
    }
    Ok(roots)
}

fn validate_response_headers(headers: &http::HeaderMap) -> Result<(), AiClientError> {
    let total_hdr_bytes: usize = headers
        .iter()
        .map(|(k, v)| k.as_str().len().saturating_add(v.len()).saturating_add(4))
        .sum();
    if total_hdr_bytes > crate::ai_runtime::AI_RESPONSE_HEADERS_RESERVE_BYTES {
        return Err(AiClientError::ResponseHeadersTooLarge);
    }

    for val in headers.get_all(CONTENT_ENCODING) {
        let s = val.to_str().unwrap_or("<non-ascii>").trim();
        if !s.is_empty() && !s.eq_ignore_ascii_case("identity") {
            return Err(AiClientError::CompressedResponseRefused);
        }
    }
    Ok(())
}

/// Reads an HTTP body into a fixed-capacity `BoundedRecvBuffer` (zero Vec doubling reallocation,
/// R2-H03) under `first_byte_deadline`, `total_deadline`, and `cancel_flag`.
async fn read_bounded_body_with_deadline(
    mut body: hyper::body::Incoming,
    max_bytes: usize,
    first_byte_deadline: Instant,
    total_deadline: Instant,
    cancel_flag: &AtomicBool,
) -> Result<BoundedRecvBuffer, AiClientError> {
    let mut out = BoundedRecvBuffer::new(max_bytes);
    let mut got_first = false;
    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err(AiClientError::Cancelled);
        }
        let now = Instant::now();
        if now >= total_deadline {
            return Err(AiClientError::TotalTimeout);
        }
        if !got_first && now >= first_byte_deadline {
            return Err(AiClientError::FirstByteTimeout);
        }
        let active_limit = if got_first {
            total_deadline
        } else {
            first_byte_deadline.min(total_deadline)
        };
        let poll_slice = active_limit
            .saturating_duration_since(now)
            .min(Duration::from_millis(25));
        match tokio::time::timeout(poll_slice, body.frame()).await {
            Ok(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref()
                    && !data.is_empty()
                {
                    got_first = true;
                    out.extend_checked(data).map_err(AiClientError::Protocol)?;
                }
            }
            Ok(Some(Err(_))) => return Err(AiClientError::HttpTransport),
            Ok(None) => return Ok(out),
            Err(_) => {}
        }
    }
}

async fn read_sse_stream_with_deadlines(
    mut body: hyper::body::Incoming,
    max_output_bytes: usize,
    first_byte_deadline: Instant,
    idle_chunk_timeout: Duration,
    total_deadline: Instant,
    cancel_flag: &AtomicBool,
    on_progress: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<ParsedCompletion, AiClientError> {
    let mut parser = BoundedSseParser::new(max_output_bytes);
    let mut got_first_substantial = false;
    let mut idle_deadline = first_byte_deadline.min(total_deadline);

    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err(AiClientError::Cancelled);
        }
        let now = Instant::now();
        if now >= total_deadline {
            return Err(AiClientError::TotalTimeout);
        }
        if now >= idle_deadline {
            return Err(if got_first_substantial {
                AiClientError::IdleChunkTimeout
            } else {
                AiClientError::FirstByteTimeout
            });
        }
        let poll_slice = idle_deadline
            .min(total_deadline)
            .saturating_duration_since(now)
            .min(Duration::from_millis(25));
        match tokio::time::timeout(poll_slice, body.frame()).await {
            Ok(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref()
                    && !data.is_empty()
                {
                    let progress = parser.feed_chunk(data).map_err(AiClientError::Protocol)?;
                    if progress.substantial_progress {
                        got_first_substantial = true;
                        idle_deadline = (Instant::now() + idle_chunk_timeout).min(total_deadline);
                        if let Some(cb) = on_progress {
                            cb(parser.output());
                        }
                    }
                }
            }
            Ok(Some(Err(_))) => return Err(AiClientError::HttpTransport),
            Ok(None) => {
                return parser.finish_eof().map_err(AiClientError::Protocol);
            }
            Err(_) => {}
        }
    }
}

async fn send_request_with_cancel_and_timeout(
    sender: &mut hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    req: Request<Full<Bytes>>,
    first_byte_deadline: Instant,
    total_deadline: Instant,
    cancel_flag: &AtomicBool,
) -> Result<hyper::Response<hyper::body::Incoming>, AiClientError> {
    let mut fut = Box::pin(sender.send_request(req));
    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err(AiClientError::Cancelled);
        }
        let now = Instant::now();
        if now >= total_deadline {
            return Err(AiClientError::TotalTimeout);
        }
        if now >= first_byte_deadline {
            return Err(AiClientError::FirstByteTimeout);
        }
        let wait = first_byte_deadline
            .min(total_deadline)
            .saturating_duration_since(now)
            .min(Duration::from_millis(25));
        if let Ok(res) = tokio::time::timeout(wait, &mut fut).await {
            return res.map_err(|_| AiClientError::HttpTransport);
        }
    }
}

impl AiProvider for OpenAiCompatProvider {
    /// Pre-approval endpoint DNS resolution routed through `AiProcessRuntime`'s bounded DNS pool (R2-H02).
    fn resolve_and_classify_endpoint(
        &self,
        proc_rt: &Arc<AiProcessRuntime>,
        base_url: &NormalizedBaseUrl,
        timeouts: AiTimeouts,
        cancel_flag: &AtomicBool,
    ) -> Result<(Vec<IpAddr>, AiEndpointClass), AiClientError> {
        let (connect_timeout, _fb, _idle, total_timeout) = self.effective_timeouts(timeouts);
        let rt_tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| AiClientError::HttpTransport)?;
        rt_tokio.block_on(async move {
            let start = Instant::now();
            let total_deadline = start + total_timeout;
            let connect_deadline = (start + connect_timeout).min(total_deadline);
            self.resolve_with_deadline(
                proc_rt,
                base_url,
                connect_deadline,
                total_deadline,
                cancel_flag,
            )
            .await
        })
    }

    fn execute_approved_chat_completion(
        &self,
        proc_rt: &Arc<AiProcessRuntime>,
        request_id: u64,
        live_ctx_provider: &(dyn Fn() -> AiLiveVerificationContext + Send + Sync),
        cred_store: &dyn CredentialStore,
        cancel_flag: &AtomicBool,
    ) -> Result<ParsedCompletion, AiClientError> {
        self.execute_approved_chat_completion_with_progress(
            proc_rt,
            request_id,
            live_ctx_provider,
            cred_store,
            cancel_flag,
            None,
        )
    }

    /// Single-concurrency, generation-bound, 604 KiB pre-reserved `/v1/models` fetch under
    /// RAII `ModelsFetchLease` and fixed-capacity `BoundedRecvBuffer` (R2-H01 / R2-H02 / R2-H03).
    fn fetch_models_managed(
        &self,
        proc_rt: &Arc<AiProcessRuntime>,
        profile: &AiConnectionProfile,
        cred_store: &dyn CredentialStore,
    ) -> Result<ModelsApplyOutcome, AiClientError> {
        let lease = proc_rt
            .begin_models_fetch(&profile.id)
            .map_err(|e| match e {
                AiRuntimeError::AiDisabled => AiClientError::AiDisabled,
                other => AiClientError::Runtime(other),
            })?;
        let cancel_flag = Arc::clone(lease.cancel_flag());

        let fetch_res: Result<Vec<String>, AiClientError> = (|| {
            let secret_opt = if profile.use_auth {
                cred_store
                    .get_secret(&profile.id)
                    .map_err(AiClientError::Credential)?
            } else {
                None
            };
            let (connect_timeout, first_byte_timeout, _idle_chunk_timeout, total_timeout) =
                self.effective_timeouts(profile.timeouts);

            let rt_tokio = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| AiClientError::HttpTransport)?;

            rt_tokio.block_on(async move {
                let start = Instant::now();
                let total_deadline = start + total_timeout;
                let connect_deadline = (start + connect_timeout).min(total_deadline);

                let (verified_ips, _class) = match self
                    .resolve_with_deadline(
                        proc_rt,
                        &profile.base_url,
                        connect_deadline,
                        total_deadline,
                        &cancel_flag,
                    )
                    .await
                {
                    Ok(v) => v,
                    Err(e) => {
                        drop(secret_opt);
                        return Err(e);
                    }
                };

                let (mut sender, conn_handle, _peer_ip) = match self
                    .connect_verified_http1(
                        &profile.base_url,
                        &verified_ips,
                        connect_deadline,
                        total_deadline,
                        &cancel_flag,
                    )
                    .await
                {
                    Ok(v) => v,
                    Err(e) => {
                        drop(secret_opt);
                        return Err(e);
                    }
                };

                let mut req_builder = Request::builder()
                    .method(Method::GET)
                    .uri(profile.base_url.models_path())
                    .header(HOST, profile.base_url.host_header_value())
                    .header(ACCEPT_ENCODING, HeaderValue::from_static("identity"));

                if let Some(secret) = secret_opt {
                    let auth_hv =
                        build_bearer_header(&secret).map_err(AiClientError::Credential)?;
                    drop(secret);
                    req_builder = req_builder.header(AUTHORIZATION, auth_hv);
                }

                let req = req_builder
                    .body(Full::new(Bytes::new()))
                    .map_err(|_| AiClientError::HttpTransport)?;

                let first_byte_deadline = (Instant::now() + first_byte_timeout).min(total_deadline);
                let resp = match send_request_with_cancel_and_timeout(
                    &mut sender,
                    req,
                    first_byte_deadline,
                    total_deadline,
                    &cancel_flag,
                )
                .await
                {
                    Ok(r) => r,
                    Err(e) => {
                        teardown_connection(sender, conn_handle).await;
                        return Err(e);
                    }
                };

                let status = resp.status();
                if status.is_redirection() {
                    teardown_connection(sender, conn_handle).await;
                    return Err(AiClientError::RedirectRefused(status.as_u16()));
                }
                if let Err(e) = validate_response_headers(resp.headers()) {
                    teardown_connection(sender, conn_handle).await;
                    return Err(e);
                }
                if status != StatusCode::OK {
                    drop(resp);
                    teardown_connection(sender, conn_handle).await;
                    return Err(AiClientError::HttpStatus {
                        status: status.as_u16(),
                        kind: AiHttpErrorKind::from_status(status.as_u16()),
                    });
                }

                let body_res = read_bounded_body_with_deadline(
                    resp.into_body(),
                    AI_MODELS_MAX_BODY_BYTES,
                    first_byte_deadline,
                    total_deadline,
                    &cancel_flag,
                )
                .await;
                teardown_connection(sender, conn_handle).await;
                let buf = body_res?;
                let parsed = parse_models_response(buf.as_slice()).map_err(AiClientError::Protocol);
                // Explicitly drop receive buffer BEFORE returning so `lease.finish` releases
                // the in-flight reservation ONLY after all receive buffers are gone (R2-H01).
                drop(buf);
                parsed
            })
        })();

        match fetch_res {
            Ok(models) => Ok(lease.finish(Ok(models))),
            Err(err) => {
                let _ = lease.finish(Err(()));
                Err(err)
            }
        }
    }
}

impl OpenAiCompatProvider {
    /// Executes an approved chat completion while optionally reporting bounded SSE streaming
    /// progress (`on_progress`) after each substantial UTF-8-assembled chunk (B-02).
    pub fn execute_approved_chat_completion_with_progress(
        &self,
        proc_rt: &Arc<AiProcessRuntime>,
        request_id: u64,
        live_ctx_provider: &(dyn Fn() -> AiLiveVerificationContext + Send + Sync),
        cred_store: &dyn CredentialStore,
        cancel_flag: &AtomicBool,
        on_progress: Option<&(dyn Fn(&str) + Send + Sync)>,
    ) -> Result<ParsedCompletion, AiClientError> {
        let runtime = proc_rt.runtime();
        let prep = {
            let live = live_ctx_provider();
            let mut rt = runtime.lock().map_err(|_| AiClientError::HttpTransport)?;
            rt.initial_pre_send_reverify(request_id, &live, Instant::now())
                .map_err(AiClientError::Invalidated)?
        };

        #[cfg(any(test, feature = "gui-test"))]
        self.hit_gate(test_gates::PreSendGatePoint::AfterInitialReverify);

        let secret_opt: Option<SecretString> = if prep.use_auth {
            #[cfg(any(test, feature = "gui-test"))]
            self.hit_gate(test_gates::PreSendGatePoint::DuringCredentialFetch);

            let s = cred_store
                .get_secret(&prep.profile_id)
                .map_err(AiClientError::Credential)?;

            #[cfg(any(test, feature = "gui-test"))]
            self.hit_gate(test_gates::PreSendGatePoint::AfterCredentialFetch);
            s
        } else {
            None
        };

        let (connect_timeout, first_byte_timeout, idle_chunk_timeout, total_timeout) =
            self.effective_timeouts(prep.timeouts);

        let rt_tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| AiClientError::HttpTransport)?;

        rt_tokio.block_on(async move {
            let start = Instant::now();
            let total_deadline = start + total_timeout;
            let connect_deadline = (start + connect_timeout).min(total_deadline);

            // Mandatory post-approval DNS re-verification via bounded tracked DNS pool (B-03 & R2-H02).
            let (re_ips, re_class) = match self
                .resolve_with_deadline(
                    proc_rt,
                    &prep.normalized_base_url,
                    connect_deadline,
                    total_deadline,
                    cancel_flag,
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    drop(secret_opt);
                    return Err(e);
                }
            };
            if re_class != prep.endpoint_class
                || !verified_ip_sets_equal(&prep.verified_ips, &re_ips)
            {
                drop(secret_opt);
                return Err(AiClientError::Dns(
                    AiDnsError::VerifiedIpsChangedAfterApproval,
                ));
            }

            let (mut sender, conn_handle, peer_ip) = match self
                .connect_verified_http1(
                    &prep.normalized_base_url,
                    &prep.verified_ips,
                    connect_deadline,
                    total_deadline,
                    cancel_flag,
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    drop(secret_opt);
                    return Err(e);
                }
            };

            #[cfg(any(test, feature = "gui-test"))]
            self.hit_gate(test_gates::PreSendGatePoint::AfterConnectPrep);
            #[cfg(any(test, feature = "gui-test"))]
            self.hit_gate(test_gates::PreSendGatePoint::BeforeFinalReverify);
            #[cfg(any(test, feature = "gui-test"))]
            self.hit_gate(test_gates::PreSendGatePoint::BeforeAtomicConsume);

            let consume_res = {
                let live = live_ctx_provider();
                #[cfg(any(test, feature = "gui-test"))]
                self.hit_gate(test_gates::PreSendGatePoint::AfterLiveContextSnapshotBeforeConsume);
                let mut rt = runtime.lock().map_err(|_| AiClientError::HttpTransport)?;
                rt.try_atomic_consume_for_send(prep.request_id, &live, peer_ip, Instant::now())
            };
            let permit = match consume_res {
                Ok(permit) => permit,
                Err(reason) => {
                    drop(secret_opt);
                    teardown_connection(sender, conn_handle).await;
                    return Err(AiClientError::Invalidated(reason));
                }
            };

            #[cfg(any(test, feature = "gui-test"))]
            self.hit_gate(test_gates::PreSendGatePoint::AfterAtomicConsumeBeforeWrite);

            if cancel_flag.load(Ordering::SeqCst) {
                drop(secret_opt);
                drop(permit);
                teardown_connection(sender, conn_handle).await;
                return Err(AiClientError::Cancelled);
            }

            let (approved_base_url, wire_body_bytes, stream, max_output_bytes, use_auth, _peer) =
                permit.into_wire_parts();

            let mut req_builder = Request::builder()
                .method(Method::POST)
                .uri(approved_base_url.chat_completions_path())
                .header(HOST, approved_base_url.host_header_value())
                .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
                .header(ACCEPT_ENCODING, HeaderValue::from_static("identity"));

            if use_auth && let Some(secret) = secret_opt {
                let auth_hv = build_bearer_header(&secret).map_err(AiClientError::Credential)?;
                drop(secret);
                req_builder = req_builder.header(AUTHORIZATION, auth_hv);
            } else {
                drop(secret_opt);
            }

            let req = req_builder
                .body(Full::new(Bytes::from(wire_body_bytes)))
                .map_err(|_| AiClientError::HttpTransport)?;

            let first_byte_deadline = (Instant::now() + first_byte_timeout).min(total_deadline);
            let resp = match send_request_with_cancel_and_timeout(
                &mut sender,
                req,
                first_byte_deadline,
                total_deadline,
                cancel_flag,
            )
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    teardown_connection(sender, conn_handle).await;
                    return Err(e);
                }
            };

            let status = resp.status();
            if status.is_redirection() {
                teardown_connection(sender, conn_handle).await;
                return Err(AiClientError::RedirectRefused(status.as_u16()));
            }
            if let Err(e) = validate_response_headers(resp.headers()) {
                teardown_connection(sender, conn_handle).await;
                return Err(e);
            }
            if status != StatusCode::OK {
                drop(resp);
                teardown_connection(sender, conn_handle).await;
                return Err(AiClientError::HttpStatus {
                    status: status.as_u16(),
                    kind: AiHttpErrorKind::from_status(status.as_u16()),
                });
            }

            let content_type = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();

            let result = if stream {
                if !content_type.starts_with("text/event-stream") {
                    drop(resp);
                    teardown_connection(sender, conn_handle).await;
                    return Err(AiClientError::InvalidContentType);
                }
                read_sse_stream_with_deadlines(
                    resp.into_body(),
                    max_output_bytes,
                    first_byte_deadline,
                    idle_chunk_timeout,
                    total_deadline,
                    cancel_flag,
                    on_progress,
                )
                .await
            } else {
                if !content_type.starts_with("application/json") {
                    drop(resp);
                    teardown_connection(sender, conn_handle).await;
                    return Err(AiClientError::InvalidContentType);
                }
                let body_res = read_bounded_body_with_deadline(
                    resp.into_body(),
                    AI_NON_STREAM_MAX_BODY_BYTES,
                    first_byte_deadline,
                    total_deadline,
                    cancel_flag,
                )
                .await;
                match body_res {
                    Ok(buf) => {
                        let parsed =
                            parse_chat_completion_non_stream(buf.as_slice(), max_output_bytes)
                                .map_err(AiClientError::Protocol);
                        drop(buf);
                        parsed
                    }
                    Err(e) => Err(e),
                }
            };

            teardown_connection(sender, conn_handle).await;
            result
        })
    }
}
