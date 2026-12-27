// SPDX-License-Identifier: Apache-2.0

//! Phase 8-5-2 + R1 comprehensive unit, boundary, race, and deterministic local mock HTTP/SSE/TLS tests.
//! Covers all 14 mock API scenarios, 7 stall-gate races, DNS 11 boundaries, 8 MiB boundaries,
//! and dedicated regression tests for independent audit findings B-01 through B-08.
//! Compiled ONLY under `#[cfg(test)]` (never included in shipping builds).

use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use momiji_storage::sha256::sha256_bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::ai_client::test_gates::{PreSendGatePoint, PreSendTestGates};
use crate::ai_client::{
    AiClientError, AiHttpErrorKind, AiProvider, BoundedRecvBuffer, DnsResolver,
    OpenAiCompatProvider,
};
use crate::ai_credentials::test_store::InMemoryCredentialStore;
use crate::ai_credentials::{
    AI_MAX_CREDENTIAL_SECRET_BYTES, CredentialError, CredentialStore, SecretString,
    UnavailableCredentialStore, build_bearer_header,
};
use crate::ai_protocol::{
    AI_JSON_ARENA_KEY_BYTES_CAP, AI_JSON_MAX_ARRAY_ELEMENTS, AI_JSON_MAX_DEPTH,
    AI_JSON_MAX_OBJECT_KEYS, AI_JSON_MAX_STRING_BYTES, AI_JSON_PARSE_WORK_BUDGET_BYTES,
    AI_MODELS_MAX_BODY_BYTES, AI_MODELS_MAX_COUNT, AI_NON_STREAM_MAX_BODY_BYTES,
    AI_SSE_MAX_CONSECUTIVE_COMMENTS, AI_SSE_MAX_EVENT_BYTES, AI_SSE_SEVEN_REGIONS_EXACT_BYTES,
    AiFinishReasonKind, AiProtocolError, BoundedSseParser, parse_chat_completion_non_stream,
    parse_models_response, validate_bounded_json, validate_bounded_json_with_budget,
    validate_bounded_json_with_stats,
};
use crate::ai_runtime::{
    AI_CONTAINER_BASE_BYTES, AI_CREDENTIAL_COEXIST_RESERVE_BYTES, AI_DIFF_BUDGET_BYTES,
    AI_DNS_MAX_RAW_RECORDS, AI_DNS_MAX_UNIQUE_IPS, AI_DNS_WORKER_RESERVE_BYTES,
    AI_MAX_ACTIVE_PROCESS, AI_MAX_AUX_WORKERS, AI_MAX_DNS_WORKERS, AI_MAX_FINISHING, AI_MAX_QUEUED,
    AI_MODELS_INFLIGHT_RESERVE_BYTES, AI_RUNTIME_MAX_BUDGET_BYTES, AiApprovalState, AiBudgetLease,
    AiBudgeted, AiBudgetedStr, AiDnsError, AiEndpointClass, AiInvalidationReason,
    AiLiveVerificationContext, AiPrepareRequestSpec, AiProcessRuntime, AiRuntime, AiRuntimeError,
    AiTargetBinding, ModelsApplyOutcome, compute_wire_json_upper_bound,
    verify_and_classify_dns_ips,
};
use crate::ai_settings::{
    AI_CONNECT_TIMEOUT_MAX_SECS, AI_CONNECT_TIMEOUT_MIN_SECS, AI_FIRST_BYTE_TIMEOUT_MAX_SECS,
    AI_FIRST_BYTE_TIMEOUT_MIN_SECS, AI_IDLE_CHUNK_TIMEOUT_MAX_SECS, AI_IDLE_CHUNK_TIMEOUT_MIN_SECS,
    AI_MAX_INPUT_BYTES, AI_MAX_INSTRUCTION_BYTES, AI_MAX_MODEL_NAME_BYTES, AI_MAX_OUTPUT_BYTES,
    AI_MAX_PROFILES, AI_MAX_SYSTEM_PROMPT_BYTES, AI_TOTAL_TIMEOUT_MAX_SECS,
    AI_TOTAL_TIMEOUT_MIN_SECS, AiConnectionProfile, AiScheme, AiSettings, AiTimeouts, AiUrlError,
    validate_and_normalize_base_url,
};
use crate::settings::{SETTINGS_SCHEMA_VERSION, SettingsLayer};

struct CountingDnsResolver {
    ips: Vec<IpAddr>,
    calls: Arc<AtomicUsize>,
}

impl CountingDnsResolver {
    fn new(ips: Vec<IpAddr>) -> (Arc<Self>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                ips,
                calls: Arc::clone(&calls),
            }),
            calls,
        )
    }
}

impl DnsResolver for CountingDnsResolver {
    fn resolve_bounded(
        &self,
        _host: &str,
        _port: u16,
        max_raw: usize,
    ) -> Result<Vec<IpAddr>, AiDnsError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut out = Vec::with_capacity(max_raw.min(AI_DNS_MAX_RAW_RECORDS));
        for &ip in &self.ips {
            if out.len() >= max_raw {
                return Err(AiDnsError::TooManyRawRecords { max: max_raw });
            }
            out.push(ip);
        }
        Ok(out)
    }
}

struct SequenceDnsResolver {
    sequence: Mutex<Vec<Vec<IpAddr>>>,
    calls: Arc<AtomicUsize>,
}

impl SequenceDnsResolver {
    fn new(seq: Vec<Vec<IpAddr>>) -> (Arc<Self>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                sequence: Mutex::new(seq),
                calls: Arc::clone(&calls),
            }),
            calls,
        )
    }
}

impl DnsResolver for SequenceDnsResolver {
    fn resolve_bounded(
        &self,
        _host: &str,
        _port: u16,
        max_raw: usize,
    ) -> Result<Vec<IpAddr>, AiDnsError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut guard = self.sequence.lock().unwrap();
        let next = if guard.len() > 1 {
            guard.remove(0)
        } else {
            guard.first().cloned().unwrap_or_default()
        };
        if next.len() > max_raw {
            return Err(AiDnsError::TooManyRawRecords { max: max_raw });
        }
        Ok(next)
    }
}

struct DelayedDnsResolver {
    delay: Duration,
    ips: Vec<IpAddr>,
}

impl DnsResolver for DelayedDnsResolver {
    fn resolve_bounded(
        &self,
        _host: &str,
        _port: u16,
        _max_raw: usize,
    ) -> Result<Vec<IpAddr>, AiDnsError> {
        std::thread::sleep(self.delay);
        Ok(self.ips.clone())
    }
}

fn sample_binding() -> AiTargetBinding {
    AiTargetBinding {
        doc_id: 1,
        view_id: 10,
        revision: 3,
        save_path_gen: 1,
        range_start: 0,
        range_end: 12,
        source_sha256: sha256_bytes(b"hello world!"),
    }
}

fn sample_live_ctx(
    rt: &AiRuntime,
    profile: &AiConnectionProfile,
    binding: AiTargetBinding,
) -> AiLiveVerificationContext {
    AiLiveVerificationContext {
        ai_enabled: rt.ai_enabled(),
        ai_enable_generation: rt.ai_enable_generation(),
        profile_id: profile.id.clone(),
        profile_generation: rt.profile_generation(),
        credential_generation: rt.credential_generation(),
        model: profile.model.clone(),
        normalized_url: profile.base_url.chat_completions_url(),
        target_binding: binding,
    }
}

/// Deterministic local mock HTTP/SSE server bound to `127.0.0.1:0` (or `[::1]:0`).
struct MockHttpServer {
    addr: SocketAddr,
    request_count: Arc<AtomicUsize>,
    last_raw_request: Arc<Mutex<Option<Vec<u8>>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockHttpServer {
    fn start<F>(bind_ip: IpAddr, handler: F) -> Self
    where
        F: Fn(
                Vec<u8>,
                tokio::net::TcpStream,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
            + Send
            + Sync
            + 'static,
    {
        let request_count = Arc::new(AtomicUsize::new(0));
        let last_raw_request = Arc::new(Mutex::new(None));
        let shutdown = Arc::new(AtomicBool::new(false));

        let rc = Arc::clone(&request_count);
        let lr = Arc::clone(&last_raw_request);
        let sd = Arc::clone(&shutdown);
        let handler = Arc::new(handler);

        let (tx, rx) = std::sync::mpsc::channel::<SocketAddr>();
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("mock server tokio runtime");
            rt.block_on(async move {
                let listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))
                    .await
                    .expect("bind mock server");
                let local_addr = listener.local_addr().expect("local_addr");
                let _ = tx.send(local_addr);
                while !sd.load(Ordering::SeqCst) {
                    match tokio::time::timeout(Duration::from_millis(25), listener.accept()).await {
                        Ok(Ok((mut stream, _))) => {
                            let rc2 = Arc::clone(&rc);
                            let lr2 = Arc::clone(&lr);
                            let h2 = Arc::clone(&handler);
                            tokio::spawn(async move {
                                let mut buf = Vec::new();
                                let mut tmp = [0u8; 4096];
                                let mut content_len = 0usize;
                                let mut header_end = None;
                                loop {
                                    match tokio::time::timeout(
                                        Duration::from_millis(500),
                                        stream.read(&mut tmp),
                                    )
                                    .await
                                    {
                                        Ok(Ok(0)) | Err(_) => break,
                                        Ok(Ok(n)) => {
                                            buf.extend_from_slice(&tmp[..n]);
                                            if header_end.is_none()
                                                && let Some(pos) =
                                                    buf.windows(4).position(|w| w == b"\r\n\r\n")
                                            {
                                                let end = pos + 4;
                                                header_end = Some(end);
                                                let hdr_str = String::from_utf8_lossy(&buf[..end]);
                                                for line in hdr_str.lines() {
                                                    if let Some((k, v)) = line.split_once(':')
                                                        && k.trim()
                                                            .eq_ignore_ascii_case("content-length")
                                                    {
                                                        content_len = v.trim().parse().unwrap_or(0);
                                                    }
                                                }
                                            }
                                            if let Some(end) = header_end
                                                && buf.len() >= end + content_len
                                            {
                                                break;
                                            }
                                        }
                                        Ok(Err(_)) => break,
                                    }
                                }
                                if !buf.is_empty() {
                                    rc2.fetch_add(1, Ordering::SeqCst);
                                    *lr2.lock().unwrap() = Some(buf.clone());
                                    h2(buf, stream).await;
                                }
                            });
                        }
                        _ => continue,
                    }
                }
            });
        });

        let addr = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("mock server start");
        Self {
            addr,
            request_count,
            last_raw_request,
            shutdown,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        match self.addr.ip() {
            IpAddr::V4(v4) => format!("http://{}:{}/v1", v4, self.addr.port()),
            IpAddr::V6(v6) => format!("http://[{}]:{}/v1", v6, self.addr.port()),
        }
    }

    fn requests(&self) -> usize {
        self.request_count.load(Ordering::SeqCst)
    }

    fn last_raw_request(&self) -> Option<Vec<u8>> {
        self.last_raw_request.lock().unwrap().clone()
    }

    fn last_request_body(&self) -> Option<Vec<u8>> {
        let guard = self.last_raw_request.lock().unwrap();
        let raw = guard.as_ref()?;
        let pos = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
        Some(raw[pos + 4..].to_vec())
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn execute_simple_approved_flow(
    provider: &OpenAiCompatProvider,
    profile: &AiConnectionProfile,
    cred_store: &dyn CredentialStore,
    verified_ips: Vec<IpAddr>,
    endpoint_class: AiEndpointClass,
    cancel_flag: &AtomicBool,
) -> (
    Result<crate::ai_protocol::ParsedCompletion, AiClientError>,
    Arc<Mutex<AiRuntime>>,
    u64,
    [u8; 32],
) {
    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    let runtime = Arc::clone(proc_rt.runtime());
    let binding = sample_binding();
    let now = Instant::now();
    let (req_id, exact_sha) = {
        let mut rt = runtime.lock().unwrap();
        rt.set_ai_enabled(true);
        let req_id = rt
            .prepare_pending_approval(
                AiPrepareRequestSpec {
                    window_id: 1,
                    profile,
                    verified_ips: &verified_ips,
                    endpoint_class,
                    system_prompt: "You are a helpful editor.",
                    user_instruction: "Summarize.",
                    target_text: "hello world!",
                    temperature_millis: Some(200),
                    max_tokens: Some(128),
                    target_binding: &binding,
                    approval_ttl: Duration::from_secs(300),
                },
                now,
            )
            .expect("prepare");
        let snap = rt.pending_snapshot(req_id).unwrap();
        let digest = snap.snapshot_digest();
        let exact_sha = snap.exact_body_sha256();
        rt.approve_and_enqueue(req_id, digest, now)
            .expect("approve");
        let _ = rt.start_next_queued(now).expect("start").unwrap();
        (req_id, exact_sha)
    };

    let rt_for_ctx = Arc::clone(&runtime);
    let profile_for_ctx = profile.clone();
    let binding_for_ctx = binding.clone();
    let live_ctx = move || {
        let rt = rt_for_ctx.lock().unwrap();
        sample_live_ctx(&rt, &profile_for_ctx, binding_for_ctx.clone())
    };

    let res = provider.execute_approved_chat_completion(
        &proc_rt,
        req_id,
        &live_ctx,
        cred_store,
        cancel_flag,
    );
    (res, runtime, req_id, exact_sha)
}

#[test]
fn ai_off_default_and_legacy_settings_layer_compat() {
    let legacy_layer = SettingsLayer::new(SETTINGS_SCHEMA_VERSION, BTreeMap::new()).unwrap();
    let loaded = AiSettings::from_settings_layer(&legacy_layer);
    assert!(!loaded.enabled);
    assert!(loaded.profiles.is_empty());
    assert!(loaded.active_profile().is_none());

    let mut settings = AiSettings::new_disabled();
    settings.enabled = true;
    let p = AiConnectionProfile::new(
        "local-ollama",
        "Local Ollama",
        "http://127.0.0.1:11434",
        "qwen2.5:7b",
        false,
    )
    .unwrap()
    .with_timeouts(AiTimeouts::clamped(1, 9999, 1, 9999));
    assert_eq!(p.timeouts.connect_secs(), AI_CONNECT_TIMEOUT_MIN_SECS);
    assert_eq!(p.timeouts.first_byte_secs(), AI_FIRST_BYTE_TIMEOUT_MAX_SECS);
    assert_eq!(p.timeouts.idle_chunk_secs(), AI_IDLE_CHUNK_TIMEOUT_MIN_SECS);
    assert_eq!(p.timeouts.total_secs(), AI_TOTAL_TIMEOUT_MAX_SECS);
    assert!(p.timeouts.connect_secs() <= AI_CONNECT_TIMEOUT_MAX_SECS);
    assert!(p.timeouts.first_byte_secs() >= AI_FIRST_BYTE_TIMEOUT_MIN_SECS);
    assert!(p.timeouts.idle_chunk_secs() <= AI_IDLE_CHUNK_TIMEOUT_MAX_SECS);
    assert!(p.timeouts.total_secs() >= AI_TOTAL_TIMEOUT_MIN_SECS);

    settings.add_profile(p).unwrap();
    settings.active_profile_id = Some("local-ollama".to_owned());

    let mut layer = SettingsLayer::new(SETTINGS_SCHEMA_VERSION, BTreeMap::new()).unwrap();
    settings.write_to_settings_layer(&mut layer);
    assert!(
        !layer
            .entries()
            .keys()
            .any(|k| k.contains("secret") || k.contains("api_key")),
        "settings must never contain API keys"
    );
    let reloaded = AiSettings::from_settings_layer(&layer);
    assert_eq!(reloaded, settings);

    let mut full = AiSettings::new_disabled();
    for i in 0..AI_MAX_PROFILES {
        full.add_profile(
            AiConnectionProfile::new(
                format!("p{i}"),
                format!("Profile {i}"),
                "http://127.0.0.1:11434/v1",
                "m",
                false,
            )
            .unwrap(),
        )
        .unwrap();
    }
    assert!(
        full.add_profile(
            AiConnectionProfile::new("p8", "Profile 8", "http://127.0.0.1:11434/v1", "m", false)
                .unwrap()
        )
        .is_err()
    );
}

#[test]
fn ai_off_zero_network_dns_keychain_activity() {
    let server = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await;
        })
    });
    let (resolver, dns_calls) = CountingDnsResolver::new(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    let provider = OpenAiCompatProvider::new().with_dns_resolver(resolver);
    let cred_store = InMemoryCredentialStore::new();
    let url = validate_and_normalize_base_url(&server.base_url()).unwrap();
    let profile = AiConnectionProfile::new("p1", "Local", &server.base_url(), "m", true).unwrap();
    let proc_rt = AiProcessRuntime::new_isolated_for_test();

    let cancel = AtomicBool::new(false);
    assert_eq!(
        provider.resolve_and_classify_endpoint(&proc_rt, &url, AiTimeouts::default(), &cancel),
        Err(AiClientError::AiDisabled)
    );
    assert_eq!(
        provider.fetch_models_managed(&proc_rt, &profile, &cred_store),
        Err(AiClientError::AiDisabled)
    );
    let mut rt = proc_rt.runtime().lock().unwrap();
    assert!(!rt.ai_enabled());
    let binding = sample_binding();
    assert_eq!(
        rt.prepare_pending_approval(
            AiPrepareRequestSpec {
                window_id: 1,
                profile: &profile,
                verified_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
                endpoint_class: AiEndpointClass::Loopback,
                system_prompt: "",
                user_instruction: "",
                target_text: "hi",
                temperature_millis: None,
                max_tokens: None,
                target_binding: &binding,
                approval_ttl: Duration::from_secs(60),
            },
            Instant::now(),
        ),
        Err(AiRuntimeError::AiDisabled)
    );

    assert_eq!(dns_calls.load(Ordering::SeqCst), 0);
    assert_eq!(server.requests(), 0);
    assert_eq!(cred_store.get_call_count(), 0);
}

#[test]
fn ai_url_rejects_userinfo_query_fragment_ctrl_and_zero_dns() {
    let ok = validate_and_normalize_base_url("http://127.0.0.1:11434").unwrap();
    assert_eq!(ok.canonical_base(), "http://127.0.0.1:11434/v1");
    assert_eq!(
        ok.chat_completions_url(),
        "http://127.0.0.1:11434/v1/chat/completions"
    );
    assert_eq!(ok.models_url(), "http://127.0.0.1:11434/v1/models");

    assert!(matches!(
        validate_and_normalize_base_url(""),
        Err(AiUrlError::Empty)
    ));
    assert!(matches!(
        validate_and_normalize_base_url("file:///etc/passwd"),
        Err(AiUrlError::UnsupportedScheme(_))
    ));
    assert!(matches!(
        validate_and_normalize_base_url("ftp://example.com/v1"),
        Err(AiUrlError::UnsupportedScheme(_))
    ));
    assert!(matches!(
        validate_and_normalize_base_url("https://user:pass@api.example.com/v1"),
        Err(AiUrlError::UserInfoDisallowed)
    ));
    assert!(matches!(
        validate_and_normalize_base_url("https://api.example.com/v1?key=1"),
        Err(AiUrlError::QueryDisallowed)
    ));
    assert!(matches!(
        validate_and_normalize_base_url("https://api.example.com/v1#frag"),
        Err(AiUrlError::FragmentDisallowed)
    ));
    assert!(matches!(
        validate_and_normalize_base_url("https://api.example.com/v1\n"),
        Err(AiUrlError::ControlOrWhitespaceChar)
    ));
    assert!(matches!(
        validate_and_normalize_base_url("https://api.example.com\\v1"),
        Err(AiUrlError::BackslashDisallowed)
    ));
    assert!(matches!(
        validate_and_normalize_base_url("https://api.example.com/v1/../v2"),
        Err(AiUrlError::ParentDirSegmentDisallowed)
    ));
    assert!(matches!(
        validate_and_normalize_base_url("https://api.example.com/%2f/v1"),
        Err(AiUrlError::AmbiguousPercentEncoding)
    ));
    assert!(matches!(
        validate_and_normalize_base_url("https://api.example.com./v1"),
        Err(AiUrlError::TrailingDotHost)
    ));
}

#[test]
fn ai_dns_11_boundary_cases_no_truncation() {
    assert_eq!(
        verify_and_classify_dns_ips(AiScheme::Https, Vec::<IpAddr>::new()),
        Err(AiDnsError::EmptyResolution)
    );
    let (ips, cls) =
        verify_and_classify_dns_ips(AiScheme::Http, [IpAddr::V4(Ipv4Addr::LOCALHOST)]).unwrap();
    assert_eq!(ips, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    assert_eq!(cls, AiEndpointClass::Loopback);
    let (_, cls6) =
        verify_and_classify_dns_ips(AiScheme::Http, [IpAddr::V6(Ipv6Addr::LOCALHOST)]).unwrap();
    assert_eq!(cls6, AiEndpointClass::Loopback);

    let ips16: Vec<IpAddr> = (1..=AI_DNS_MAX_UNIQUE_IPS as u8)
        .map(|i| IpAddr::V4(Ipv4Addr::new(127, 0, 0, i)))
        .collect();
    let (verified16, cls16) = verify_and_classify_dns_ips(AiScheme::Http, ips16).unwrap();
    assert_eq!(verified16.len(), AI_DNS_MAX_UNIQUE_IPS);
    assert_eq!(cls16, AiEndpointClass::Loopback);

    let ips17: Vec<IpAddr> = (1..=17u8)
        .map(|i| IpAddr::V4(Ipv4Addr::new(127, 0, 0, i)))
        .collect();
    assert_eq!(
        verify_and_classify_dns_ips(AiScheme::Http, ips17),
        Err(AiDnsError::TooManyUniqueIps {
            max: AI_DNS_MAX_UNIQUE_IPS
        })
    );

    let mut ips16_plus_ext: Vec<IpAddr> = (1..=16u8)
        .map(|i| IpAddr::V4(Ipv4Addr::new(127, 0, 0, i)))
        .collect();
    ips16_plus_ext.push(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)));
    assert_eq!(
        verify_and_classify_dns_ips(AiScheme::Http, ips16_plus_ext),
        Err(AiDnsError::TooManyUniqueIps {
            max: AI_DNS_MAX_UNIQUE_IPS
        })
    );

    let mixed_lan = [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
    ];
    assert_eq!(
        verify_and_classify_dns_ips(AiScheme::Http, mixed_lan),
        Err(AiDnsError::HttpNonLoopbackDisallowed)
    );
    assert_eq!(
        verify_and_classify_dns_ips(AiScheme::Https, mixed_lan)
            .unwrap()
            .1,
        AiEndpointClass::LanHttps
    );

    let mapped_loopback = IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped());
    let mapped_lan = IpAddr::V6(Ipv4Addr::new(192, 168, 1, 10).to_ipv6_mapped());
    let (norm_lb, cls_lb) = verify_and_classify_dns_ips(AiScheme::Http, [mapped_loopback]).unwrap();
    assert_eq!(norm_lb, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    assert_eq!(cls_lb, AiEndpointClass::Loopback);
    assert_eq!(
        verify_and_classify_dns_ips(AiScheme::Http, [mapped_lan]),
        Err(AiDnsError::HttpNonLoopbackDisallowed)
    );

    let (deduped, _) = verify_and_classify_dns_ips(
        AiScheme::Http,
        [IpAddr::V4(Ipv4Addr::LOCALHOST), mapped_loopback],
    )
    .unwrap();
    assert_eq!(deduped.len(), 1);

    let raw64 = vec![IpAddr::V4(Ipv4Addr::LOCALHOST); AI_DNS_MAX_RAW_RECORDS];
    assert!(verify_and_classify_dns_ips(AiScheme::Http, raw64).is_ok());
    let raw65 = vec![IpAddr::V4(Ipv4Addr::LOCALHOST); AI_DNS_MAX_RAW_RECORDS + 1];
    assert_eq!(
        verify_and_classify_dns_ips(AiScheme::Http, raw65),
        Err(AiDnsError::TooManyRawRecords {
            max: AI_DNS_MAX_RAW_RECORDS
        })
    );

    for non_lb in [
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1)),
        IpAddr::V6("fe80::1".parse().unwrap()),
    ] {
        assert_eq!(
            verify_and_classify_dns_ips(AiScheme::Http, [non_lb]),
            Err(AiDnsError::HttpNonLoopbackDisallowed)
        );
    }

    let mut rt = AiRuntime::new();
    rt.set_ai_enabled(true);
    let profile =
        AiConnectionProfile::new("p1", "Local", "http://127.0.0.1:11434", "m", false).unwrap();
    let binding = sample_binding();
    let now = Instant::now();
    let id = rt
        .prepare_pending_approval(
            AiPrepareRequestSpec {
                window_id: 1,
                profile: &profile,
                verified_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
                endpoint_class: AiEndpointClass::Loopback,
                system_prompt: "",
                user_instruction: "",
                target_text: "hello world!",
                temperature_millis: None,
                max_tokens: None,
                target_binding: &binding,
                approval_ttl: Duration::from_secs(60),
            },
            now,
        )
        .unwrap();
    let digest = rt.pending_snapshot(id).unwrap().snapshot_digest();
    rt.approve_and_enqueue(id, digest, now).unwrap();
    let _ = rt.start_next_queued(now).unwrap().unwrap();
    let live = sample_live_ctx(&rt, &profile, binding);
    assert_eq!(
        rt.try_atomic_consume_for_send(id, &live, IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), now)
            .unwrap_err(),
        AiInvalidationReason::VerifiedIpsMismatch
    );
}

#[test]
fn ai_consent_rejects_naive_concat_collision_and_double_consume() {
    let mut rt = AiRuntime::new();
    rt.set_ai_enabled(true);
    let profile =
        AiConnectionProfile::new("p1", "Local", "http://127.0.0.1:11434", "m", false).unwrap();
    let binding = sample_binding();
    let now = Instant::now();

    let id1 = rt
        .prepare_pending_approval(
            AiPrepareRequestSpec {
                window_id: 1,
                profile: &profile,
                verified_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
                endpoint_class: AiEndpointClass::Loopback,
                system_prompt: "a",
                user_instruction: "bc",
                target_text: "",
                temperature_millis: None,
                max_tokens: None,
                target_binding: &binding,
                approval_ttl: Duration::from_secs(60),
            },
            now,
        )
        .unwrap();
    let id2 = rt
        .prepare_pending_approval(
            AiPrepareRequestSpec {
                window_id: 1,
                profile: &profile,
                verified_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
                endpoint_class: AiEndpointClass::Loopback,
                system_prompt: "ab",
                user_instruction: "c",
                target_text: "",
                temperature_millis: None,
                max_tokens: None,
                target_binding: &binding,
                approval_ttl: Duration::from_secs(60),
            },
            now,
        )
        .unwrap();

    let d1 = rt.pending_snapshot(id1).unwrap().snapshot_digest();
    let d2 = rt.pending_snapshot(id2).unwrap().snapshot_digest();
    assert_ne!(
        d1, d2,
        "length-prefixed canonical digest must prevent concat collisions"
    );

    rt.approve_and_enqueue(id1, d1, now).unwrap();
    let _ = rt.start_next_queued(now).unwrap().unwrap();
    let live = sample_live_ctx(&rt, &profile, binding);
    assert!(
        rt.try_atomic_consume_for_send(id1, &live, IpAddr::V4(Ipv4Addr::LOCALHOST), now)
            .is_ok()
    );
    assert_eq!(
        rt.try_atomic_consume_for_send(id1, &live, IpAddr::V4(Ipv4Addr::LOCALHOST), now)
            .unwrap_err(),
        AiInvalidationReason::InvalidState
    );
    rt.cancel_request(id2);
    rt.mark_worker_finishing(id1, true);
    rt.release_finished(id1);
    assert_eq!(rt.dynamic_reserved_bytes(), 0);
}

#[test]
fn ai_pre_send_reverify_7_gates_race() {
    let all_gates = [
        PreSendGatePoint::AfterInitialReverify,
        PreSendGatePoint::DuringCredentialFetch,
        PreSendGatePoint::AfterCredentialFetch,
        PreSendGatePoint::AfterConnectPrep,
        PreSendGatePoint::BeforeFinalReverify,
        PreSendGatePoint::BeforeAtomicConsume,
        PreSendGatePoint::AfterAtomicConsumeBeforeWrite,
    ];

    for (idx, target_gate) in all_gates.into_iter().enumerate() {
        let server = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
            Box::pin(async move {
                let body = r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            })
        });

        let profile = AiConnectionProfile::new("p1", "Local", &server.base_url(), "m", true)
            .unwrap()
            .with_stream(false);
        let cred_store = Arc::new(InMemoryCredentialStore::new());
        cred_store
            .set_secret(
                "p1",
                &SecretString::new("sk-test-secret-token".to_owned()).unwrap(),
            )
            .unwrap();

        let proc_rt = AiProcessRuntime::new_isolated_for_test();
        let runtime = Arc::clone(proc_rt.runtime());
        let binding = sample_binding();
        let now = Instant::now();
        let (req_id, cancel_flag) = {
            let mut rt = runtime.lock().unwrap();
            rt.set_ai_enabled(true);
            let req_id = rt
                .prepare_pending_approval(
                    AiPrepareRequestSpec {
                        window_id: 1,
                        profile: &profile,
                        verified_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
                        endpoint_class: AiEndpointClass::Loopback,
                        system_prompt: "sys",
                        user_instruction: "inst",
                        target_text: "hello world!",
                        temperature_millis: None,
                        max_tokens: None,
                        target_binding: &binding,
                        approval_ttl: Duration::from_secs(60),
                    },
                    now,
                )
                .unwrap();
            let digest = rt.pending_snapshot(req_id).unwrap().snapshot_digest();
            rt.approve_and_enqueue(req_id, digest, now).unwrap();
            rt.start_next_queued(now).unwrap().unwrap()
        };

        let barrier_enter = Arc::new(Barrier::new(2));
        let barrier_resume = Arc::new(Barrier::new(2));
        let b_enter_hook = Arc::clone(&barrier_enter);
        let b_resume_hook = Arc::clone(&barrier_resume);

        let provider = OpenAiCompatProvider::new().with_test_gates(PreSendTestGates::new(
            Arc::new(move |point| {
                if point == target_gate {
                    b_enter_hook.wait();
                    b_resume_hook.wait();
                }
            }),
        ));

        let proc_worker = Arc::clone(&proc_rt);
        let profile_worker = profile.clone();
        let binding_worker = binding.clone();
        let cred_worker = Arc::clone(&cred_store);
        let cancel_worker = Arc::clone(&cancel_flag);
        let worker = std::thread::spawn(move || {
            let rt_ctx = Arc::clone(proc_worker.runtime());
            let p_ctx = profile_worker.clone();
            let b_ctx = binding_worker.clone();
            let live_ctx = move || {
                let rt = rt_ctx.lock().unwrap();
                sample_live_ctx(&rt, &p_ctx, b_ctx.clone())
            };
            provider.execute_approved_chat_completion(
                &proc_worker,
                req_id,
                &live_ctx,
                cred_worker.as_ref(),
                cancel_worker.as_ref(),
            )
        });

        barrier_enter.wait();
        {
            let mut rt = runtime.lock().unwrap();
            match idx % 5 {
                0 => rt.set_ai_enabled(false),
                1 => {
                    rt.cancel_request(req_id);
                }
                2 => rt.bump_profile_generation(),
                3 => rt.bump_credential_generation(),
                _ => rt.invalidate_for_document_change(binding.doc_id),
            }
        }
        barrier_resume.wait();

        let res = worker.join().expect("worker join");
        assert!(res.is_err(), "gate {target_gate:?} must stop send");
        if target_gate != PreSendGatePoint::AfterAtomicConsumeBeforeWrite {
            assert_eq!(
                server.requests(),
                0,
                "pre-consume invalidation at {target_gate:?} MUST send 0 HTTP requests"
            );
            if matches!(
                target_gate,
                PreSendGatePoint::BeforeFinalReverify | PreSendGatePoint::BeforeAtomicConsume
            ) {
                assert!(
                    matches!(res, Err(AiClientError::Invalidated(_))),
                    "expected Invalidated at linearization gate {target_gate:?}, got {res:?}"
                );
            } else {
                assert!(
                    matches!(
                        res,
                        Err(AiClientError::Invalidated(_)) | Err(AiClientError::Cancelled)
                    ),
                    "expected Invalidated or Cancelled before send at {target_gate:?}, got {res:?}"
                );
            }
        } else {
            assert_eq!(
                server.requests(),
                0,
                "post-consume pre-write cancel at Gate 7 aborted before writing HTTP"
            );
            assert_eq!(res, Err(AiClientError::Cancelled));
        }

        {
            let mut rt = runtime.lock().unwrap();
            rt.release_finished(req_id);
            assert_eq!(
                rt.dynamic_reserved_bytes(),
                0,
                "dynamic charge must return to 0 B after gate {target_gate:?}"
            );
        }
    }
}

#[test]
fn ai_runtime_8mib_10_budget_and_concurrency_boundaries() {
    assert_eq!(AI_RUNTIME_MAX_BUDGET_BYTES, 8 * 1024 * 1024);
    assert_eq!(AI_SSE_SEVEN_REGIONS_EXACT_BYTES, 420 * 1024 + 4);
    assert_eq!(AI_CREDENTIAL_COEXIST_RESERVE_BYTES, 5 * 1024);
    assert_eq!(AI_MODELS_INFLIGHT_RESERVE_BYTES, 604 * 1024);
    assert_eq!(AI_DIFF_BUDGET_BYTES, 512 * 1024);

    let max_wire = compute_wire_json_upper_bound(
        AI_MAX_INPUT_BYTES,
        AI_MAX_INSTRUCTION_BYTES,
        AI_MAX_SYSTEM_PROMPT_BYTES,
        AI_MAX_MODEL_NAME_BYTES,
        256,
    )
    .unwrap();
    assert_eq!(max_wire, 445_952);
    assert!(compute_wire_json_upper_bound(usize::MAX, 1, 0, 0, 0).is_none());

    let mut rt = AiRuntime::new();
    rt.set_ai_enabled(true);
    assert_eq!(rt.reserved_bytes(), AI_CONTAINER_BASE_BYTES);
    assert_eq!(rt.dynamic_reserved_bytes(), 0);

    let avail = rt.available_budget_bytes();
    assert!(rt.can_admit_bytes(avail).is_ok());
    assert!(matches!(
        rt.can_admit_bytes(avail + 1),
        Err(AiRuntimeError::BudgetExceeded { .. })
    ));
    assert_eq!(
        rt.can_admit_bytes(usize::MAX),
        Err(AiRuntimeError::BudgetOverflow)
    );

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
    let lease = proc_rt.begin_models_fetch("p1").unwrap();
    assert!(
        proc_rt.runtime().lock().unwrap().reserved_bytes()
            >= AI_CONTAINER_BASE_BYTES + AI_MODELS_INFLIGHT_RESERVE_BYTES
    );
    assert_eq!(
        lease.finish(Ok(vec!["m1".to_owned(), "m2".to_owned()])),
        ModelsApplyOutcome::Applied
    );
    proc_rt.runtime().lock().unwrap().clear_cached_models();
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );

    rt.reserve_diff_budget().unwrap();
    assert!(rt.peak_reserved_bytes() <= AI_RUNTIME_MAX_BUDGET_BYTES);
    rt.release_diff_budget();
    assert_eq!(rt.dynamic_reserved_bytes(), 0);

    let big_src = "s".repeat(64 * 1024);
    let big_prop = "p".repeat(128 * 1024);
    for i in 0..9u64 {
        rt.store_proposal(i + 1, 1, 1, &big_src, &big_prop, true)
            .unwrap();
    }
    assert_eq!(rt.proposals_count(), 8);
    let single_prop = 64 * 1024 + 128 * 1024 + 4 * 1024;
    assert!(rt.peak_reserved_bytes() >= AI_CONTAINER_BASE_BYTES + 9 * single_prop);

    let mut diffs = 0usize;
    while rt.reserve_diff_budget().is_ok() {
        diffs += 1;
    }
    while rt.available_budget_bytes() >= single_prop {
        let p_fill =
            AiConnectionProfile::new("fill", "Fill", "http://127.0.0.1:11434", "m", false).unwrap();
        let b_fill = sample_binding();
        if rt
            .prepare_pending_approval(
                AiPrepareRequestSpec {
                    window_id: 99,
                    profile: &p_fill,
                    verified_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
                    endpoint_class: AiEndpointClass::Loopback,
                    system_prompt: "",
                    user_instruction: "",
                    target_text: &"f".repeat(48 * 1024),
                    temperature_millis: None,
                    max_tokens: None,
                    target_binding: &b_fill,
                    approval_ttl: Duration::from_secs(60),
                },
                Instant::now(),
            )
            .is_err()
        {
            break;
        }
    }
    assert!(rt.available_budget_bytes() < single_prop);
    let allocs_before_reject = rt.owned_alloc_events();
    let reject_res = rt.store_proposal(99, 1, 1, &big_src, &big_prop, true);
    assert!(matches!(
        reject_res,
        Err(AiRuntimeError::BudgetExceeded { .. })
    ));
    assert_eq!(
        rt.owned_alloc_events(),
        allocs_before_reject,
        "budget rejection MUST perform 0 owned allocations / clones"
    );
    for _ in 0..diffs {
        rt.release_diff_budget();
    }
    rt.set_ai_enabled(false);
    rt.set_ai_enabled(true);
    rt.clear_proposals();
    assert_eq!(rt.dynamic_reserved_bytes(), 0);

    let profile = AiConnectionProfile::new("p1", "Local", "http://127.0.0.1:11434", "m", false)
        .unwrap()
        .with_stream(true);
    let binding = sample_binding();
    let now = Instant::now();
    let mut active_ids = Vec::new();
    for win in 1..=3u64 {
        let id = rt
            .prepare_pending_approval(
                AiPrepareRequestSpec {
                    window_id: win,
                    profile: &profile,
                    verified_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
                    endpoint_class: AiEndpointClass::Loopback,
                    system_prompt: "",
                    user_instruction: "",
                    target_text: "hello world!",
                    temperature_millis: None,
                    max_tokens: None,
                    target_binding: &binding,
                    approval_ttl: Duration::from_secs(60),
                },
                now,
            )
            .unwrap();
        let d = rt.pending_snapshot(id).unwrap().snapshot_digest();
        rt.approve_and_enqueue(id, d, now).unwrap();
        if let Some((req_id, _)) = rt.start_next_queued(now).unwrap() {
            active_ids.push(req_id);
        }
    }
    assert_eq!(rt.active_count(), AI_MAX_ACTIVE_PROCESS);
    assert_eq!(rt.queued_count(), 1);
    for win in 4..=6u64 {
        let id = rt
            .prepare_pending_approval(
                AiPrepareRequestSpec {
                    window_id: win,
                    profile: &profile,
                    verified_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
                    endpoint_class: AiEndpointClass::Loopback,
                    system_prompt: "",
                    user_instruction: "",
                    target_text: "hi",
                    temperature_millis: None,
                    max_tokens: None,
                    target_binding: &binding,
                    approval_ttl: Duration::from_secs(60),
                },
                now,
            )
            .unwrap();
        let d = rt.pending_snapshot(id).unwrap().snapshot_digest();
        rt.approve_and_enqueue(id, d, now).unwrap();
    }
    assert_eq!(rt.queued_count(), AI_MAX_QUEUED);
    let extra_id = rt
        .prepare_pending_approval(
            AiPrepareRequestSpec {
                window_id: 7,
                profile: &profile,
                verified_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
                endpoint_class: AiEndpointClass::Loopback,
                system_prompt: "",
                user_instruction: "",
                target_text: "hi",
                temperature_millis: None,
                max_tokens: None,
                target_binding: &binding,
                approval_ttl: Duration::from_secs(60),
            },
            now,
        )
        .unwrap();
    let extra_d = rt.pending_snapshot(extra_id).unwrap().snapshot_digest();
    assert_eq!(
        rt.approve_and_enqueue(extra_id, extra_d, now),
        Err(AiRuntimeError::QueueCapacityFull { max: AI_MAX_QUEUED })
    );

    rt.set_ai_enabled(false);
    assert!(
        rt.dynamic_reserved_bytes() > 0,
        "active workers still hold reserve until exit"
    );
    for id in active_ids {
        rt.mark_worker_finishing(id, false);
        assert!(rt.dynamic_reserved_bytes() > 0);
        rt.release_finished(id);
    }
    assert_eq!(rt.dynamic_reserved_bytes(), 0);
    assert_eq!(rt.reserved_bytes(), AI_CONTAINER_BASE_BYTES);
}

#[test]
fn ai_bounded_json_validator_enforces_all_limits_including_unknown_fields() {
    let depth32 = format!(
        "{}{}",
        "[".repeat(AI_JSON_MAX_DEPTH),
        "]".repeat(AI_JSON_MAX_DEPTH)
    );
    assert!(validate_bounded_json(depth32.as_bytes()).is_ok());
    let depth33 = format!(
        "{{\"unknown\":{}{}}}",
        "[".repeat(AI_JSON_MAX_DEPTH),
        "]".repeat(AI_JSON_MAX_DEPTH)
    );
    assert_eq!(
        validate_bounded_json(depth33.as_bytes()),
        Err(AiProtocolError::JsonDepthExceeded {
            max: AI_JSON_MAX_DEPTH
        })
    );

    let keys64 = (0..AI_JSON_MAX_OBJECT_KEYS)
        .map(|i| format!("\"k{i}\":1"))
        .collect::<Vec<_>>()
        .join(",");
    assert!(validate_bounded_json(format!("{{{keys64}}}").as_bytes()).is_ok());
    let keys65 = (0..=AI_JSON_MAX_OBJECT_KEYS)
        .map(|i| format!("\"k{i}\":1"))
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(
        validate_bounded_json(format!("{{\"unknown\":{{{keys65}}}}}").as_bytes()),
        Err(AiProtocolError::JsonObjectKeysExceeded {
            max: AI_JSON_MAX_OBJECT_KEYS
        })
    );

    assert_eq!(
        validate_bounded_json(br#"{"unknown":{"a":1,"\u0061":2}}"#),
        Err(AiProtocolError::JsonDuplicateKey)
    );

    let arr256 = vec!["1"; AI_JSON_MAX_ARRAY_ELEMENTS].join(",");
    assert!(validate_bounded_json(format!("[{arr256}]").as_bytes()).is_ok());
    let arr257 = vec!["1"; AI_JSON_MAX_ARRAY_ELEMENTS + 1].join(",");
    assert_eq!(
        validate_bounded_json(format!("{{\"unknown\":[{arr257}]}}").as_bytes()),
        Err(AiProtocolError::JsonArrayElementsExceeded {
            max: AI_JSON_MAX_ARRAY_ELEMENTS
        })
    );

    let s_ok = format!("\"{}\"", "a".repeat(AI_JSON_MAX_STRING_BYTES));
    assert!(validate_bounded_json(s_ok.as_bytes()).is_ok());
    let s_too_big = format!("\"{}\"", "a".repeat(AI_JSON_MAX_STRING_BYTES + 1));
    assert_eq!(
        validate_bounded_json(s_too_big.as_bytes()),
        Err(AiProtocolError::JsonStringTooLong {
            max: AI_JSON_MAX_STRING_BYTES
        })
    );

    let tc = br#"{"choices":[{"message":{"content":"","tool_calls":[{"id":"1"}]},"finish_reason":"stop"}]}"#;
    assert_eq!(
        parse_chat_completion_non_stream(tc, AI_MAX_OUTPUT_BYTES),
        Err(AiProtocolError::ToolCallsDisallowed)
    );
    let fc = br#"{"choices":[{"message":{"content":"","function_call":{"name":"sh"}},"finish_reason":"stop"}]}"#;
    assert_eq!(
        parse_chat_completion_non_stream(fc, AI_MAX_OUTPUT_BYTES),
        Err(AiProtocolError::ToolCallsDisallowed)
    );
}

#[test]
fn ai_bounded_sse_parser_utf8_split_multidata_post_stop_and_flood() {
    let full_sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"紅葉エディタ🌸\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let mut parser = BoundedSseParser::new(AI_MAX_OUTPUT_BYTES);
    for b in full_sse.as_bytes() {
        parser.feed_chunk(&[*b]).unwrap();
    }
    let done = parser.finish_eof().unwrap();
    assert_eq!(done.content, "紅葉エディタ🌸");
    assert_eq!(done.finish_reason, "stop");

    let mut p_bad_eof = BoundedSseParser::new(AI_MAX_OUTPUT_BYTES);
    p_bad_eof.feed_chunk(&[0xE7, 0xB4]).unwrap();
    assert_eq!(p_bad_eof.finish_eof(), Err(AiProtocolError::InvalidUtf8));

    let mut p_multi = BoundedSseParser::new(AI_MAX_OUTPUT_BYTES);
    let line33k = format!("data: {}\n", "x".repeat(33 * 1024));
    p_multi.feed_chunk(line33k.as_bytes()).unwrap();
    assert_eq!(
        p_multi.feed_chunk(line33k.as_bytes()),
        Err(AiProtocolError::SseEventTooLarge {
            max: AI_SSE_MAX_EVENT_BYTES
        })
    );

    let mut p_post = BoundedSseParser::new(AI_MAX_OUTPUT_BYTES);
    p_post
        .feed_chunk(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
        )
        .unwrap();
    assert_eq!(
        p_post.feed_chunk(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"extra\"},\"finish_reason\":null}]}\n\n"
        ),
        Err(AiProtocolError::ConflictingPostStopChunk)
    );

    let mut p_conflict = BoundedSseParser::new(AI_MAX_OUTPUT_BYTES);
    p_conflict
        .feed_chunk(b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n")
        .unwrap();
    assert_eq!(
        p_conflict
            .feed_chunk(b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n"),
        Err(AiProtocolError::ConflictingPostStopChunk)
    );

    let mut p_comm = BoundedSseParser::new(AI_MAX_OUTPUT_BYTES);
    for _ in 0..AI_SSE_MAX_CONSECUTIVE_COMMENTS {
        let prog = p_comm.feed_chunk(b": keepalive\n").unwrap();
        assert!(!prog.substantial_progress);
    }
    assert_eq!(
        p_comm.feed_chunk(b": keepalive\n"),
        Err(AiProtocolError::SseCommentFlood)
    );

    let mut p_eof = BoundedSseParser::new(AI_MAX_OUTPUT_BYTES);
    p_eof
        .feed_chunk(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
        )
        .unwrap();
    assert_eq!(
        p_eof.finish_eof(),
        Err(AiProtocolError::IncompleteStreamEof)
    );
}

#[test]
fn ai_credentials_redaction_limits_and_fail_closed() {
    let secret = SecretString::new("sk-very-secret-key-12345".to_owned()).unwrap();
    assert_eq!(format!("{secret:?}"), "[REDACTED]");
    assert_eq!(format!("{secret}"), "[REDACTED]");
    assert!(!format!("{secret:?}").contains("sk-very-secret"));

    let hv = build_bearer_header(&secret).unwrap();
    assert!(hv.is_sensitive());

    assert!(SecretString::new("a".repeat(AI_MAX_CREDENTIAL_SECRET_BYTES)).is_ok());
    assert!(matches!(
        SecretString::new("a".repeat(AI_MAX_CREDENTIAL_SECRET_BYTES + 1)),
        Err(CredentialError::SecretTooLong { .. })
    ));
    assert_eq!(
        SecretString::new(String::new()).unwrap_err(),
        CredentialError::EmptySecret
    );
    assert_eq!(
        SecretString::new("bad\r\nheader".to_owned()).unwrap_err(),
        CredentialError::InvalidSecretCharacters
    );

    let unavail = UnavailableCredentialStore;
    assert!(matches!(
        unavail.set_secret("p1", &secret),
        Err(CredentialError::Unavailable(_))
    ));
    assert!(matches!(
        unavail.get_secret("p1"),
        Err(CredentialError::Unavailable(_))
    ));
}

#[test]
fn ai_mock_http_sse_scenarios_1_to_11_and_models() {
    let s1 = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let body =
                r#"{"choices":[{"message":{"content":"要約結果です"},"finish_reason":"stop"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        })
    });
    let p1 = AiConnectionProfile::new("p1", "Local", &s1.base_url(), "qwen", false)
        .unwrap()
        .with_stream(false);
    let provider = OpenAiCompatProvider::new();
    let creds = InMemoryCredentialStore::new();
    let cancel = AtomicBool::new(false);
    let (res1, rt1, id1, exact_sha1) = execute_simple_approved_flow(
        &provider,
        &p1,
        &creds,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        &cancel,
    );
    let parsed1 = res1.expect("scenario 1 ok");
    assert_eq!(parsed1.content, "要約結果です");
    assert_eq!(s1.requests(), 1);
    let wire_received = s1.last_request_body().unwrap();
    assert_eq!(sha256_bytes(&wire_received), exact_sha1);
    {
        let mut rt = rt1.lock().unwrap();
        assert_eq!(rt.request_state(id1), Some(AiApprovalState::Consumed));
        rt.mark_worker_finishing(id1, true);
        rt.release_finished(id1);
        assert_eq!(rt.dynamic_reserved_bytes(), 0);
    }

    let s2 = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
            let _ = s.write_all(hdr.as_bytes()).await;
            let sse = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"日本語テスト\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            for chunk in sse.as_bytes().chunks(5) {
                let frame = format!("{:x}\r\n", chunk.len());
                let _ = s.write_all(frame.as_bytes()).await;
                let _ = s.write_all(chunk).await;
                let _ = s.write_all(b"\r\n").await;
                let _ = s.flush().await;
            }
            let _ = s.write_all(b"0\r\n\r\n").await;
        })
    });
    let p2 = AiConnectionProfile::new("p2", "Local", &s2.base_url(), "qwen", false)
        .unwrap()
        .with_stream(true);
    let (res2, rt2, id2, _) = execute_simple_approved_flow(
        &provider,
        &p2,
        &creds,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        &cancel,
    );
    assert_eq!(res2.expect("scenario 2 ok").content, "日本語テスト");
    rt2.lock().unwrap().release_finished(id2);

    let s6 = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
            let _ = s.write_all(hdr.as_bytes()).await;
            let first =
                "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n";
            let _ = s.write_all(first.as_bytes()).await;
            let _ = s.flush().await;
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(40)).await;
                if s.write_all(b": keepalive\n").await.is_err() {
                    break;
                }
                let _ = s.flush().await;
            }
        })
    });
    let p6 = AiConnectionProfile::new("p6", "Local", &s6.base_url(), "qwen", false)
        .unwrap()
        .with_stream(true);
    let fast_timeout_provider = OpenAiCompatProvider::new().with_test_timeout_overrides_ms(
        Some(1000),
        Some(1000),
        Some(150),
        Some(2000),
    );
    let (res6, rt6, id6, _) = execute_simple_approved_flow(
        &fast_timeout_provider,
        &p6,
        &creds,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        &cancel,
    );
    assert_eq!(res6, Err(AiClientError::IdleChunkTimeout));
    rt6.lock().unwrap().release_finished(id6);

    let s4 = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n";
            let _ = s.write_all(resp.as_bytes()).await;
        })
    });
    let p4 = AiConnectionProfile::new("p4", "Local", &s4.base_url(), "qwen", false)
        .unwrap()
        .with_stream(true);
    let (res4, rt4, id4, _) = execute_simple_approved_flow(
        &provider,
        &p4,
        &creds,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        &cancel,
    );
    assert_eq!(
        res4,
        Err(AiClientError::Protocol(
            AiProtocolError::IncompleteStreamEof
        ))
    );
    rt4.lock().unwrap().release_finished(id4);

    let s5 = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let big = "a".repeat(AI_NON_STREAM_MAX_BODY_BYTES + 1024);
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                big.len()
            );
            let _ = s.write_all(hdr.as_bytes()).await;
            let _ = s.write_all(big.as_bytes()).await;
        })
    });
    let p5 = AiConnectionProfile::new("p5", "Local", &s5.base_url(), "qwen", false)
        .unwrap()
        .with_stream(false);
    let (res5, rt5, id5, _) = execute_simple_approved_flow(
        &provider,
        &p5,
        &creds,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        &cancel,
    );
    assert!(matches!(
        res5,
        Err(AiClientError::Protocol(
            AiProtocolError::BodyTooLarge { .. }
        ))
    ));
    rt5.lock().unwrap().release_finished(id5);

    let s7 = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: 2\r\n\r\n{}";
            let _ = s.write_all(resp.as_bytes()).await;
        })
    });
    let p7 = AiConnectionProfile::new("p7", "Local", &s7.base_url(), "qwen", false)
        .unwrap()
        .with_stream(false);
    let (res7, rt7, id7, _) = execute_simple_approved_flow(
        &provider,
        &p7,
        &creds,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        &cancel,
    );
    assert_eq!(res7, Err(AiClientError::CompressedResponseRefused));
    rt7.lock().unwrap().release_finished(id7);

    for code in [401u16, 429, 500] {
        let s8 = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), move |_req, mut s| {
            Box::pin(async move {
                let body = r#"{"error":"denied"}"#;
                let resp = format!(
                    "HTTP/1.1 {} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    code,
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            })
        });
        let p8 = AiConnectionProfile::new("p8", "Local", &s8.base_url(), "qwen", true)
            .unwrap()
            .with_stream(false);
        let c8 = InMemoryCredentialStore::new();
        c8.set_secret(
            "p8",
            &SecretString::new("sk-do-not-leak-me".to_owned()).unwrap(),
        )
        .unwrap();
        let (res8, rt8, id8, _) = execute_simple_approved_flow(
            &provider,
            &p8,
            &c8,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            AiEndpointClass::Loopback,
            &cancel,
        );
        match res8 {
            Err(AiClientError::HttpStatus { status, kind }) => {
                assert_eq!(status, code);
                assert_eq!(kind, AiHttpErrorKind::from_status(code));
            }
            other => panic!("expected HttpStatus({code}), got {other:?}"),
        }
        assert_eq!(
            s8.requests(),
            1,
            "MUST perform 0 automatic retries on HTTP {code}"
        );
        rt8.lock().unwrap().release_finished(id8);
    }

    let target_server = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await;
        })
    });
    let target_loc = format!("{}/chat/completions", target_server.base_url());
    let s10 = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), move |_req, mut s| {
        let loc = target_loc.clone();
        Box::pin(async move {
            let resp =
                format!("HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\n\r\n");
            let _ = s.write_all(resp.as_bytes()).await;
        })
    });
    let p10 = AiConnectionProfile::new("p10", "Local", &s10.base_url(), "qwen", true)
        .unwrap()
        .with_stream(false);
    let c10 = InMemoryCredentialStore::new();
    c10.set_secret(
        "p10",
        &SecretString::new("sk-redirect-secret".to_owned()).unwrap(),
    )
    .unwrap();
    let (res10, rt10, id10, _) = execute_simple_approved_flow(
        &provider,
        &p10,
        &c10,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        &cancel,
    );
    assert_eq!(res10, Err(AiClientError::RedirectRefused(302)));
    assert_eq!(target_server.requests(), 0);
    rt10.lock().unwrap().release_finished(id10);

    let s_models = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let body = r#"{"data":[{"id":"qwen2.5:7b"},{"id":"llama3.2:3b"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        })
    });
    let p_models =
        AiConnectionProfile::new("pm", "Local", &s_models.base_url(), "qwen", false).unwrap();
    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
    let outcome = provider
        .fetch_models_managed(&proc_rt, &p_models, &creds)
        .unwrap();
    assert_eq!(outcome, ModelsApplyOutcome::Applied);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().cached_models(),
        &["qwen2.5:7b".to_owned(), "llama3.2:3b".to_owned()]
    );
    assert_eq!(
        parse_models_response(br#"{"data":[{"id":"ok"}]}"#).unwrap(),
        vec!["ok"]
    );
}

#[test]
fn ai_tls_self_signed_and_hostname_mismatch_rejected() {
    use rustls::RootCertStore;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer};
    use std::process::Command;

    let base_tmp = std::env::var_os("MOMIJI_EXTERNAL_TMP")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("momiji-p8-5-2-tls-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&base_tmp);

    let ca_key = base_tmp.join("ca.key.pem");
    let ca_cert = base_tmp.join("ca.cert.pem");
    let ca_cert_der_path = base_tmp.join("ca.cert.der");
    let ca_ok = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=MomijiTestCA",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
            "-keyout",
        ])
        .arg(&ca_key)
        .arg("-out")
        .arg(&ca_cert)
        .output()
        .is_ok_and(|o| o.status.success());
    if !ca_ok {
        let _ = std::fs::remove_dir_all(&base_tmp);
        return;
    }
    let _ = Command::new("openssl")
        .args(["x509", "-in"])
        .arg(&ca_cert)
        .args(["-outform", "DER", "-out"])
        .arg(&ca_cert_der_path)
        .output();
    let Ok(ca_der) = std::fs::read(&ca_cert_der_path) else {
        let _ = std::fs::remove_dir_all(&base_tmp);
        return;
    };

    let gen_leaf = |cn: &str, san: &str, prefix: &str| -> Option<(Vec<u8>, Vec<u8>)> {
        let key_pem = base_tmp.join(format!("{prefix}.key.pem"));
        let csr_pem = base_tmp.join(format!("{prefix}.csr.pem"));
        let ext_cfg = base_tmp.join(format!("{prefix}.ext"));
        let cert_pem = base_tmp.join(format!("{prefix}.cert.pem"));
        let cert_der = base_tmp.join(format!("{prefix}.cert.der"));
        let key_der = base_tmp.join(format!("{prefix}.key.der"));
        std::fs::write(
            &ext_cfg,
            format!("basicConstraints=critical,CA:FALSE\nsubjectAltName=DNS:{san}\n"),
        )
        .ok()?;
        let ok1 = Command::new("openssl")
            .args([
                "req",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-subj",
                &format!("/CN={cn}"),
                "-keyout",
            ])
            .arg(&key_pem)
            .arg("-out")
            .arg(&csr_pem)
            .output()
            .ok()?
            .status
            .success();
        if !ok1 {
            return None;
        }
        let ok2 = Command::new("openssl")
            .args(["x509", "-req", "-in"])
            .arg(&csr_pem)
            .arg("-CA")
            .arg(&ca_cert)
            .arg("-CAkey")
            .arg(&ca_key)
            .args(["-CAcreateserial", "-days", "1", "-extfile"])
            .arg(&ext_cfg)
            .arg("-out")
            .arg(&cert_pem)
            .output()
            .ok()?
            .status
            .success();
        if !ok2 {
            return None;
        }
        let _ = Command::new("openssl")
            .args(["x509", "-in"])
            .arg(&cert_pem)
            .args(["-outform", "DER", "-out"])
            .arg(&cert_der)
            .output()
            .ok()?;
        let _ = Command::new("openssl")
            .args(["pkcs8", "-topk8", "-nocrypt", "-in"])
            .arg(&key_pem)
            .args(["-outform", "DER", "-out"])
            .arg(&key_der)
            .output()
            .ok()?;
        let c = std::fs::read(&cert_der).ok()?;
        let k = std::fs::read(&key_der).ok()?;
        Some((c, k))
    };

    let Some((good_cert, good_key)) = gen_leaf("localhost", "localhost", "good") else {
        let _ = std::fs::remove_dir_all(&base_tmp);
        return;
    };
    let Some((wrong_cert, wrong_key)) = gen_leaf("other.example", "other.example", "wrong") else {
        let _ = std::fs::remove_dir_all(&base_tmp);
        return;
    };
    let _ = std::fs::remove_dir_all(&base_tmp);

    let start_tls_server = |cert_der: Vec<u8>, key_der: Vec<u8>| {
        let reqs = Arc::new(AtomicUsize::new(0));
        let reqs_c = Arc::clone(&reqs);
        let shutdown = Arc::new(AtomicBool::new(false));
        let sd = Arc::clone(&shutdown);
        let (tx, rx) = std::sync::mpsc::channel::<SocketAddr>();
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let server_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
                    rustls::crypto::ring::default_provider(),
                ))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(cert_der)],
                    PrivateKeyDer::Pkcs8(key_der.into()),
                )
                .unwrap();
                let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let _ = tx.send(addr);
                while !sd.load(Ordering::SeqCst) {
                    if let Ok(Ok((tcp, _))) =
                        tokio::time::timeout(Duration::from_millis(25), listener.accept()).await
                    {
                        let acc = acceptor.clone();
                        let rc = Arc::clone(&reqs_c);
                        tokio::spawn(async move {
                            if let Ok(mut tls) = acc.accept(tcp).await {
                                let mut buf = [0u8; 2048];
                                if let Ok(n) = tls.read(&mut buf).await
                                    && n > 0
                                {
                                    rc.fetch_add(1, Ordering::SeqCst);
                                    let body = r#"{"choices":[{"message":{"content":"tls ok"},"finish_reason":"stop"}]}"#;
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                        body.len(),
                                        body
                                    );
                                    let _ = tls.write_all(resp.as_bytes()).await;
                                    let _ = tls.shutdown().await;
                                }
                            }
                        });
                    }
                }
            });
        });
        let addr = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        (addr, reqs, shutdown, handle)
    };

    let (resolver_v4, _) = CountingDnsResolver::new(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);

    let (addr1, reqs1, sd1, h1) = start_tls_server(good_cert.clone(), good_key.clone());
    let p_tls1 = AiConnectionProfile::new(
        "tls1",
        "TLS Self-Signed",
        &format!("https://localhost:{}/v1", addr1.port()),
        "m",
        false,
    )
    .unwrap()
    .with_stream(false);
    let default_provider = OpenAiCompatProvider::new()
        .with_dns_resolver(Arc::clone(&resolver_v4) as Arc<dyn DnsResolver>);
    let creds = InMemoryCredentialStore::new();
    let cancel = AtomicBool::new(false);
    let (res1, rt1, id1, _) = execute_simple_approved_flow(
        &default_provider,
        &p_tls1,
        &creds,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        &cancel,
    );
    assert_eq!(res1, Err(AiClientError::TlsFailed));
    assert_eq!(reqs1.load(Ordering::SeqCst), 0);
    rt1.lock().unwrap().release_finished(id1);
    sd1.store(true, Ordering::SeqCst);
    let _ = h1.join();

    let (addr2, reqs2, sd2, h2) = start_tls_server(wrong_cert, wrong_key);
    let mut wrong_roots = RootCertStore::empty();
    wrong_roots
        .add(CertificateDer::from(ca_der.clone()))
        .unwrap();
    let mismatch_provider = OpenAiCompatProvider::new()
        .with_dns_resolver(Arc::clone(&resolver_v4) as Arc<dyn DnsResolver>)
        .with_test_root_certs(wrong_roots);
    let p_tls2 = AiConnectionProfile::new(
        "tls2",
        "TLS Mismatch",
        &format!("https://localhost:{}/v1", addr2.port()),
        "m",
        false,
    )
    .unwrap()
    .with_stream(false);
    let (res2, rt2, id2, _) = execute_simple_approved_flow(
        &mismatch_provider,
        &p_tls2,
        &creds,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        &cancel,
    );
    assert_eq!(res2, Err(AiClientError::TlsFailed));
    assert_eq!(reqs2.load(Ordering::SeqCst), 0);
    rt2.lock().unwrap().release_finished(id2);
    sd2.store(true, Ordering::SeqCst);
    let _ = h2.join();

    let (addr3, reqs3, sd3, h3) = start_tls_server(good_cert, good_key);
    let mut good_roots = RootCertStore::empty();
    good_roots.add(CertificateDer::from(ca_der)).unwrap();
    let trusted_provider = OpenAiCompatProvider::new()
        .with_dns_resolver(resolver_v4)
        .with_test_root_certs(good_roots);
    let p_tls3 = AiConnectionProfile::new(
        "tls3",
        "TLS Good",
        &format!("https://localhost:{}/v1", addr3.port()),
        "m",
        false,
    )
    .unwrap()
    .with_stream(false);
    let (res3, rt3, id3, _) = execute_simple_approved_flow(
        &trusted_provider,
        &p_tls3,
        &creds,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        &cancel,
    );
    assert_eq!(res3.expect("trusted TLS ok").content, "tls ok");
    assert_eq!(reqs3.load(Ordering::SeqCst), 1);
    rt3.lock().unwrap().release_finished(id3);
    sd3.store(true, Ordering::SeqCst);
    let _ = h3.join();
}

#[test]
fn ai_proxy_env_vars_ignored_direct_connect() {
    if std::env::var_os("MOMIJI_AI_PROXY_CHILD").is_some() {
        let server = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
            Box::pin(async move {
                let body =
                    r#"{"choices":[{"message":{"content":"direct-ok"},"finish_reason":"stop"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            })
        });
        let profile = AiConnectionProfile::new("px", "Local", &server.base_url(), "qwen", false)
            .unwrap()
            .with_stream(false);
        let provider = OpenAiCompatProvider::new();
        let creds = InMemoryCredentialStore::new();
        let cancel = AtomicBool::new(false);
        let (res, rt, id, _) = execute_simple_approved_flow(
            &provider,
            &profile,
            &creds,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            AiEndpointClass::Loopback,
            &cancel,
        );
        assert_eq!(
            res.expect("direct connect must bypass proxy env").content,
            "direct-ok"
        );
        assert_eq!(server.requests(), 1);
        rt.lock().unwrap().release_finished(id);
        return;
    }

    let exe = std::env::current_exe().expect("current_exe");
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            "ai_tests::ai_proxy_env_vars_ignored_direct_connect",
            "--nocapture",
        ])
        .env("MOMIJI_AI_PROXY_CHILD", "1")
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("http_proxy", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("https_proxy", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1")
        .env("all_proxy", "http://127.0.0.1:1")
        .output()
        .expect("spawn proxy test child");
    assert!(
        out.status.success(),
        "proxy child test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn ai_mock_ipv6_loopback_sse_if_available() {
    if std::net::TcpListener::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0)).is_err() {
        return;
    }
    let server = MockHttpServer::start(IpAddr::V6(Ipv6Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let resp = concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"ipv6-ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            let _ = s.write_all(resp.as_bytes()).await;
        })
    });
    let profile = AiConnectionProfile::new("v6", "Local6", &server.base_url(), "qwen", false)
        .unwrap()
        .with_stream(true);
    let provider = OpenAiCompatProvider::new();
    let creds = InMemoryCredentialStore::new();
    let cancel = AtomicBool::new(false);
    let (res, rt, id, _) = execute_simple_approved_flow(
        &provider,
        &profile,
        &creds,
        vec![IpAddr::V6(Ipv6Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        &cancel,
    );
    assert_eq!(res.expect("IPv6 loopback SSE ok").content, "ipv6-ok");
    rt.lock().unwrap().release_finished(id);
}

// ============================================================================
// Phase 8-5-2-R1 Dedicated Regression Tests for Independent Audit B-01..B-08
// ============================================================================

#[test]
fn r1_b01_approved_request_matches_actual_wire_path_host_body_and_rejects_mismatch() {
    let server = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let body = r#"{"choices":[{"message":{"content":"verified"},"finish_reason":"stop"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        })
    });
    let profile = AiConnectionProfile::new(
        "b01",
        "Local",
        &format!("http://127.0.0.1:{}/custom/v1", server.addr.port()),
        "qwen2.5",
        false,
    )
    .unwrap()
    .with_stream(false);
    let provider = OpenAiCompatProvider::new();
    let creds = InMemoryCredentialStore::new();
    let cancel = AtomicBool::new(false);

    // 1. Positive: actual received request line, Host header, and exact body SHA-256 match snapshot.
    let (res, rt, id, exact_sha) = execute_simple_approved_flow(
        &provider,
        &profile,
        &creds,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        &cancel,
    );
    assert_eq!(res.unwrap().content, "verified");
    let raw = server.last_raw_request().unwrap();
    let raw_str = String::from_utf8_lossy(&raw);
    assert!(raw_str.starts_with("POST /custom/v1/chat/completions HTTP/1.1\r\n"));
    assert!(
        raw_str
            .to_ascii_lowercase()
            .contains(&format!("host: 127.0.0.1:{}", server.addr.port()))
    );
    assert_eq!(
        sha256_bytes(&server.last_request_body().unwrap()),
        exact_sha
    );
    rt.lock().unwrap().release_finished(id);

    // 2. Negative: live context URL/model mismatch MUST reject with 0 HTTP requests sent.
    let server2 = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await;
        })
    });
    let p2 = AiConnectionProfile::new("b01-neg", "Local", &server2.base_url(), "qwen", false)
        .unwrap()
        .with_stream(false);
    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    let binding = sample_binding();
    let now = Instant::now();
    let req_id = {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.set_ai_enabled(true);
        let id = rt
            .prepare_pending_approval(
                AiPrepareRequestSpec {
                    window_id: 1,
                    profile: &p2,
                    verified_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
                    endpoint_class: AiEndpointClass::Loopback,
                    system_prompt: "",
                    user_instruction: "",
                    target_text: "hello world!",
                    temperature_millis: None,
                    max_tokens: None,
                    target_binding: &binding,
                    approval_ttl: Duration::from_secs(60),
                },
                now,
            )
            .unwrap();
        let d = rt.pending_snapshot(id).unwrap().snapshot_digest();
        rt.approve_and_enqueue(id, d, now).unwrap();
        rt.start_next_queued(now).unwrap().unwrap().0
    };
    let rt_ref = Arc::clone(proc_rt.runtime());
    let p2_clone = p2.clone();
    let b_clone = binding.clone();
    let mismatched_ctx = move || {
        let rt = rt_ref.lock().unwrap();
        let mut ctx = sample_live_ctx(&rt, &p2_clone, b_clone.clone());
        ctx.model = "tampered-model".to_owned();
        ctx
    };
    let err = provider.execute_approved_chat_completion(
        &proc_rt,
        req_id,
        &mismatched_ctx,
        &creds,
        &cancel,
    );
    assert_eq!(
        err,
        Err(AiClientError::Invalidated(
            AiInvalidationReason::ModelOrUrlChanged
        ))
    );
    assert_eq!(server2.requests(), 0);
    proc_rt.runtime().lock().unwrap().release_finished(req_id);
}

#[test]
fn r1_b02_real_owned_capacity_spare_cap_8mib_exact_and_panic_release() {
    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.set_ai_enabled(true);

        // Spare capacity in String MUST be accounted against the 8 MiB budget (not just len()).
        let mut huge_cap_src = String::with_capacity(5 * 1024 * 1024);
        huge_cap_src.push_str("tiny");
        let mut huge_cap_prop = String::with_capacity(4 * 1024 * 1024);
        huge_cap_prop.push_str("tiny");
        // len() is only 8 bytes, but actual capacity() is 9 MiB > 8 MiB => MUST reject!
        assert!(matches!(
            rt.store_proposal_owned(1, 1, 1, huge_cap_src, huge_cap_prop, true),
            Err(AiRuntimeError::BudgetExceeded { .. })
        ));
        assert_eq!(rt.dynamic_reserved_bytes(), 0);

        // Exact 8 MiB boundary: fill to exact available_budget_bytes() succeeds; +1 B fails.
        let avail = rt.available_budget_bytes();
        assert!(rt.can_admit_bytes(avail).is_ok());
        assert!(matches!(
            rt.can_admit_bytes(avail + 1),
            Err(AiRuntimeError::BudgetExceeded { .. })
        ));
    }

    // Panic inside a tracked background worker MUST still release its reservation via AiWorkerLease.
    let profile =
        AiConnectionProfile::new("p-panic", "Local", "http://127.0.0.1:11434", "m", false).unwrap();
    let binding = sample_binding();
    let now = Instant::now();
    let req_id = {
        let mut rt = proc_rt.runtime().lock().unwrap();
        let id = rt
            .prepare_pending_approval(
                AiPrepareRequestSpec {
                    window_id: 1,
                    profile: &profile,
                    verified_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
                    endpoint_class: AiEndpointClass::Loopback,
                    system_prompt: "",
                    user_instruction: "",
                    target_text: "hello world!",
                    temperature_millis: None,
                    max_tokens: None,
                    target_binding: &binding,
                    approval_ttl: Duration::from_secs(60),
                },
                now,
            )
            .unwrap();
        let d = rt.pending_snapshot(id).unwrap().snapshot_digest();
        rt.approve_and_enqueue(id, d, now).unwrap();
        rt.start_next_queued(now).unwrap().unwrap().0
    };
    assert!(proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes() > 0);

    proc_rt
        .spawn_tracked_worker(req_id, |_rt, _lease| {
            panic!("simulated worker panic");
        })
        .unwrap();
    proc_rt.shutdown_and_join_all();
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0,
        "AiWorkerLease must release reservation even on worker panic"
    );
}

#[test]
fn r1_b03_dns_streaming_raw_cap_and_post_approval_rebinding_rejected() {
    // 1. Streaming raw cap: iterator yields 10,000 records, verify_and_classify_dns_ips stops at 65th.
    let yielded = Arc::new(AtomicUsize::new(0));
    let yielded_c = Arc::clone(&yielded);
    let iter = (0..10_000).map(move |_| {
        yielded_c.fetch_add(1, Ordering::SeqCst);
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    });
    assert_eq!(
        verify_and_classify_dns_ips(AiScheme::Http, iter),
        Err(AiDnsError::TooManyRawRecords {
            max: AI_DNS_MAX_RAW_RECORDS
        })
    );
    assert_eq!(
        yielded.load(Ordering::SeqCst),
        AI_DNS_MAX_RAW_RECORDS + 1,
        "must stop at 65th raw record without unbounded collection"
    );

    // 2. Post-approval DNS rebinding: approved with 127.0.0.1, re-resolution returns a LAN address
    //    (or a different loopback 127.0.0.2) => MUST reject before TCP connect with 0 HTTP requests.
    let server = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await;
        })
    });
    let (seq_dns, dns_calls) = SequenceDnsResolver::new(vec![
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))],
    ]);
    let provider = OpenAiCompatProvider::new().with_dns_resolver(seq_dns);
    let profile = AiConnectionProfile::new(
        "rebind",
        "Local",
        &format!("http://localhost:{}/v1", server.addr.port()),
        "qwen",
        false,
    )
    .unwrap()
    .with_stream(false);
    let pre_proc = AiProcessRuntime::new_isolated_for_test();
    pre_proc.runtime().lock().unwrap().set_ai_enabled(true);
    let pre_cancel = AtomicBool::new(false);
    let (approved_ips, cls) = provider
        .resolve_and_classify_endpoint(
            &pre_proc,
            &profile.base_url,
            AiTimeouts::default(),
            &pre_cancel,
        )
        .unwrap();
    assert_eq!(approved_ips, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);

    let creds = InMemoryCredentialStore::new();
    let cancel = AtomicBool::new(false);
    let (res, rt, id, _) =
        execute_simple_approved_flow(&provider, &profile, &creds, approved_ips, cls, &cancel);
    assert_eq!(
        res,
        Err(AiClientError::Dns(
            AiDnsError::VerifiedIpsChangedAfterApproval
        ))
    );
    assert_eq!(dns_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        server.requests(),
        0,
        "DNS rebinding after approval must send 0 HTTP requests"
    );
    rt.lock().unwrap().release_finished(id);
}

#[test]
fn r1_b04_models_generation_stale_discard_budget_and_text_isolation() {
    let server = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let body = r#"{"data":[{"id":"model-new"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        })
    });
    let profile =
        AiConnectionProfile::new("m1", "Local", &server.base_url(), "qwen", false).unwrap();
    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    let provider = OpenAiCompatProvider::new();
    let creds = InMemoryCredentialStore::new();

    // 1. Start old fetch lease, bump generation (simulating profile change), verify stale discard.
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
    let stale_lease = proc_rt.begin_models_fetch("m1").unwrap();
    proc_rt.runtime().lock().unwrap().bump_profile_generation();
    assert_eq!(
        stale_lease.finish(Ok(vec!["stale-model".to_owned()])),
        ModelsApplyOutcome::StaleDiscarded
    );
    assert!(proc_rt.runtime().lock().unwrap().cached_models().is_empty());

    let outcome = provider
        .fetch_models_managed(&proc_rt, &profile, &creds)
        .unwrap();
    assert_eq!(outcome, ModelsApplyOutcome::Applied);

    let raw_req = String::from_utf8_lossy(&server.last_raw_request().unwrap()).into_owned();
    assert!(raw_req.starts_with("GET /v1/models HTTP/1.1\r\n"));
    assert!(server.last_request_body().unwrap().is_empty());

    {
        let mut rt = proc_rt.runtime().lock().unwrap();
        assert_eq!(rt.cached_models(), &["model-new".to_owned()]);
        rt.bump_profile_generation();
        assert!(rt.cached_models().is_empty());
        assert_eq!(rt.dynamic_reserved_bytes(), 0);
    }
}

#[test]
fn r1_b05_process_shared_runtime_concurrent_windows_and_worker_tracking() {
    // 1. AiProcessRuntime::global() always returns the exact same process-wide instance.
    let g1 = AiProcessRuntime::global();
    let g2 = AiProcessRuntime::global();
    assert!(Arc::ptr_eq(g1, g2));

    // 2. Multiple concurrent windows share one 8 MiB budget and 2-worker process cap.
    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
    let barrier = Arc::new(Barrier::new(3));
    let profile =
        AiConnectionProfile::new("p-conc", "Local", "http://127.0.0.1:11434", "m", false).unwrap();
    let binding = sample_binding();
    let now = Instant::now();

    let mut active_ids = Vec::new();
    for win in 1..=2u64 {
        let mut rt = proc_rt.runtime().lock().unwrap();
        let id = rt
            .prepare_pending_approval(
                AiPrepareRequestSpec {
                    window_id: win,
                    profile: &profile,
                    verified_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
                    endpoint_class: AiEndpointClass::Loopback,
                    system_prompt: "",
                    user_instruction: "",
                    target_text: "hello world!",
                    temperature_millis: None,
                    max_tokens: None,
                    target_binding: &binding,
                    approval_ttl: Duration::from_secs(60),
                },
                now,
            )
            .unwrap();
        let d = rt.pending_snapshot(id).unwrap().snapshot_digest();
        rt.approve_and_enqueue(id, d, now).unwrap();
        let (aid, _) = rt.start_next_queued(now).unwrap().unwrap();
        active_ids.push(aid);
    }
    for aid in active_ids {
        let b = Arc::clone(&barrier);
        proc_rt
            .spawn_tracked_worker(aid, move |_rt, lease| {
                b.wait();
                lease.mark_completed_ok();
            })
            .unwrap();
    }
    assert_eq!(proc_rt.tracked_worker_count(), 2);
    barrier.wait();
    proc_rt.shutdown_and_join_all();
    assert_eq!(proc_rt.tracked_worker_count(), 0);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
}

#[test]
fn r1_b06_timeout_and_cancel_across_dns_connect_firstbyte_sse_and_total() {
    // 1. Stalled DNS respects connect_timeout (120ms) without hanging.
    let slow_dns = Arc::new(DelayedDnsResolver {
        delay: Duration::from_secs(3),
        ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
    });
    let dns_timeout_provider = OpenAiCompatProvider::new()
        .with_dns_resolver(slow_dns)
        .with_test_timeout_overrides_ms(Some(120), Some(500), Some(500), Some(1000));
    let p_dns = AiConnectionProfile::new("dns-to", "Local", "http://localhost:11434", "m", false)
        .unwrap()
        .with_stream(false);
    let creds = InMemoryCredentialStore::new();
    let cancel = AtomicBool::new(false);
    let t0 = Instant::now();
    let (res_dns, rt_dns, id_dns, _) = execute_simple_approved_flow(
        &dns_timeout_provider,
        &p_dns,
        &creds,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        &cancel,
    );
    assert_eq!(res_dns, Err(AiClientError::ConnectTimeout));
    assert!(t0.elapsed() < Duration::from_secs(1));
    rt_dns.lock().unwrap().release_finished(id_dns);

    // 2. Intermittent substantial SSE chunks MUST NOT extend total_timeout indefinitely.
    let s_drip = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
            let _ = s.write_all(hdr.as_bytes()).await;
            for _ in 0..30 {
                let chunk = "data: {\"choices\":[{\"delta\":{\"content\":\"x\"},\"finish_reason\":null}]}\n\n";
                if s.write_all(chunk.as_bytes()).await.is_err() {
                    break;
                }
                let _ = s.flush().await;
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
    });
    let p_drip = AiConnectionProfile::new("drip", "Local", &s_drip.base_url(), "qwen", false)
        .unwrap()
        .with_stream(true);
    let total_cap_provider = OpenAiCompatProvider::new().with_test_timeout_overrides_ms(
        Some(500),
        Some(500),
        Some(200),
        Some(250),
    );
    let (res_drip, rt_drip, id_drip, _) = execute_simple_approved_flow(
        &total_cap_provider,
        &p_drip,
        &creds,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        &cancel,
    );
    assert_eq!(res_drip, Err(AiClientError::TotalTimeout));
    rt_drip.lock().unwrap().release_finished(id_drip);
}

#[test]
fn r1_b07_json_parse_work_budget_keys_escapes_nesting_and_unknown_fields() {
    // Huge keys nested across levels exceeding 128 KiB cumulative parse work MUST be rejected.
    let big_key_30k = "k".repeat(30 * 1024);
    let nested_over_budget = format!(
        "{{\"{k}1\":{{\"{k}2\":{{\"{k}3\":{{\"{k}4\":{{\"{k}5\":1}}}}}}}}}}",
        k = big_key_30k
    );
    assert_eq!(
        validate_bounded_json(nested_over_budget.as_bytes()),
        Err(AiProtocolError::JsonParseBudgetExceeded {
            max: AI_JSON_PARSE_WORK_BUDGET_BYTES
        })
    );

    // Normal bounded JSON reports peak work memory well within 128 KiB.
    let peak = validate_bounded_json_with_budget(
        br#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#,
        AI_JSON_PARSE_WORK_BUDGET_BYTES,
    )
    .unwrap();
    assert!(peak < AI_JSON_PARSE_WORK_BUDGET_BYTES);

    // Unknown finish_reason is classified safely without echoing untrusted text.
    let weird =
        br#"{"choices":[{"message":{"content":"ok"},"finish_reason":"sk-secret-reflected"}]}"#;
    let err = parse_chat_completion_non_stream(weird, AI_MAX_OUTPUT_BYTES).unwrap_err();
    assert_eq!(
        err,
        AiProtocolError::IncompleteFinishReason(AiFinishReasonKind::Other)
    );
    assert!(!format!("{err}").contains("sk-secret-reflected"));
    assert!(!format!("{err:?}").contains("sk-secret-reflected"));
}

#[test]
fn r1_b08_reflected_secret_and_document_text_never_leak_in_errors() {
    let secret_marker = "sk-reflected-secret-9999";
    let doc_marker = "CONFIDENTIAL-USER-TEXT-XYZ";

    // Server reflects both API key and document text in HTTP 401/400/500 bodies,
    // Content-Type header, and Content-Encoding header.
    let cases = [
        (
            "HTTP 401 reflected body",
            format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{{\"error\":\"invalid {secret_marker} for {doc_marker}\"}}",
                format!("{{\"error\":\"invalid {secret_marker} for {doc_marker}\"}}").len()
            ),
        ),
        (
            "HTTP 500 reflected body",
            format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\nleaked {secret_marker} {doc_marker}",
                format!("leaked {secret_marker} {doc_marker}").len()
            ),
        ),
        (
            "Invalid Content-Type reflecting secret",
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/{secret_marker}-{doc_marker}\r\nContent-Length: 2\r\n\r\n{{}}"
            ),
        ),
        (
            "Compressed Content-Encoding reflecting secret",
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip-{secret_marker}-{doc_marker}\r\nContent-Length: 2\r\n\r\n{{}}"
            ),
        ),
        (
            "Malformed JSON reflecting secret",
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\nnot-json-{secret_marker}-{doc_marker}",
                format!("not-json-{secret_marker}-{doc_marker}").len()
            ),
        ),
    ];

    let provider = OpenAiCompatProvider::new();
    let cancel = AtomicBool::new(false);

    for (label, raw_resp) in cases {
        let server = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), move |_req, mut s| {
            let r = raw_resp.clone();
            Box::pin(async move {
                let _ = s.write_all(r.as_bytes()).await;
            })
        });
        let profile = AiConnectionProfile::new("b08", "Local", &server.base_url(), "qwen", true)
            .unwrap()
            .with_stream(false);
        let creds = InMemoryCredentialStore::new();
        creds
            .set_secret("b08", &SecretString::new(secret_marker.to_owned()).unwrap())
            .unwrap();
        let (res, rt, id, _) = execute_simple_approved_flow(
            &provider,
            &profile,
            &creds,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            AiEndpointClass::Loopback,
            &cancel,
        );
        let err = res.expect_err(label);
        let disp = format!("{err}");
        let dbg = format!("{err:?}");
        assert!(
            !disp.contains(secret_marker) && !disp.contains(doc_marker),
            "{label}: Display leaked secret/doc: {disp}"
        );
        assert!(
            !dbg.contains(secret_marker) && !dbg.contains(doc_marker),
            "{label}: Debug leaked secret/doc: {dbg}"
        );
        if let Some(src) = err.source() {
            let sdisp = format!("{src}");
            let sdbg = format!("{src:?}");
            assert!(!sdisp.contains(secret_marker) && !sdisp.contains(doc_marker));
            assert!(!sdbg.contains(secret_marker) && !sdbg.contains(doc_marker));
        }
        rt.lock().unwrap().release_finished(id);
    }
}

// ============================================================================
// Phase 8-5-2-R2 Dedicated Regression Tests (R2-H01, R2-H02, R2-H03, R2-V01)
// ============================================================================

#[test]
fn r2_h01_models_single_concurrency_busy_and_separated_reservation_lifetime() {
    use std::sync::Condvar;

    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let gate_srv = Arc::clone(&gate);

    let server = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), move |_req, mut s| {
        let g = Arc::clone(&gate_srv);
        Box::pin(async move {
            // Send headers + first chunk so the client holds an active receive buffer, then stall.
            let body = r#"{"data":[{"id":"old-model"}]}"#;
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(hdr.as_bytes()).await;
            let _ = s.write_all(&body.as_bytes()[..10]).await;
            let _ = s.flush().await;

            // Signal test thread that first fetch is holding live buffers, then wait to be released.
            {
                let (lock, cv) = &*g;
                let mut state = lock.lock().unwrap();
                state.0 = true;
                cv.notify_all();
                while !state.1 {
                    state = cv.wait(state).unwrap();
                }
            }
            let _ = s.write_all(&body.as_bytes()[10..]).await;
            let _ = s.flush().await;
        })
    });

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
    let profile =
        AiConnectionProfile::new("r2h01", "Local", &server.base_url(), "m", false).unwrap();
    let creds = Arc::new(InMemoryCredentialStore::new());

    let proc_w = Arc::clone(&proc_rt);
    let prof_w = profile.clone();
    let creds_w = Arc::clone(&creds);
    let h1 = std::thread::spawn(move || {
        let provider = OpenAiCompatProvider::new();
        provider.fetch_models_managed(&proc_w, &prof_w, creds_w.as_ref())
    });

    // Wait until the first fetch is actively in flight and holding buffers on the server gate.
    {
        let (lock, cv) = &*gate;
        let mut state = lock.lock().unwrap();
        while !state.0 {
            state = cv.wait(state).unwrap();
        }
    }

    // 1. Concurrent second fetch MUST be rejected with ModelsFetchBusy and send 0 extra HTTP requests.
    let provider2 = OpenAiCompatProvider::new();
    let reqs_before = server.requests();
    assert_eq!(
        provider2.fetch_models_managed(&proc_rt, &profile, creds.as_ref()),
        Err(AiClientError::Runtime(AiRuntimeError::ModelsFetchBusy))
    );
    assert_eq!(
        server.requests(),
        reqs_before,
        "busy rejection must not send any extra HTTP request"
    );

    // 2. Cache clearing, profile/credential bump, and AI OFF MUST NOT release in-flight reservation
    //    while the old fetch still owns live receive buffers.
    {
        let mut rt = proc_rt.runtime().lock().unwrap();
        assert_eq!(
            rt.models_inflight_reserved_bytes(),
            AI_MODELS_INFLIGHT_RESERVE_BYTES
        );
        rt.clear_cached_models();
        assert_eq!(
            rt.models_inflight_reserved_bytes(),
            AI_MODELS_INFLIGHT_RESERVE_BYTES
        );
        rt.bump_profile_generation();
        assert_eq!(
            rt.models_inflight_reserved_bytes(),
            AI_MODELS_INFLIGHT_RESERVE_BYTES
        );
        rt.bump_credential_generation();
        assert_eq!(
            rt.models_inflight_reserved_bytes(),
            AI_MODELS_INFLIGHT_RESERVE_BYTES
        );
        rt.set_ai_enabled(false);
        assert_eq!(
            rt.models_inflight_reserved_bytes(),
            AI_MODELS_INFLIGHT_RESERVE_BYTES
        );
    }

    // Release server gate so old fetch finishes and drops its buffers + ModelsFetchLease.
    {
        let (lock, cv) = &*gate;
        let mut state = lock.lock().unwrap();
        state.1 = true;
        cv.notify_all();
    }
    let res1 = h1.join().unwrap();
    // Because AI was turned OFF / cancelled while stalled, old result MUST NOT populate cache.
    assert!(
        matches!(
            res1,
            Err(AiClientError::Cancelled) | Ok(ModelsApplyOutcome::StaleDiscarded)
        ),
        "expected Cancelled or StaleDiscarded, got {res1:?}"
    );
    {
        let rt = proc_rt.runtime().lock().unwrap();
        assert!(rt.cached_models().is_empty());
        assert_eq!(rt.models_inflight_reserved_bytes(), 0);
        assert_eq!(rt.dynamic_reserved_bytes(), 0);
    }

    // 3. Panic while holding ModelsFetchLease MUST still release reservation once via RAII Drop.
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
    let proc_panic = Arc::clone(&proc_rt);
    let hp = std::thread::spawn(move || {
        let _lease = proc_panic.begin_models_fetch("r2h01").unwrap();
        panic!("simulated panic during models fetch");
    });
    assert!(hp.join().is_err());
    {
        let rt = proc_rt.runtime().lock().unwrap();
        assert!(!rt.is_models_fetch_inflight());
        assert_eq!(rt.models_inflight_reserved_bytes(), 0);
        assert_eq!(rt.dynamic_reserved_bytes(), 0);
    }
}

#[test]
fn r2_h02_bounded_dns_workers_cap_tracking_reservation_and_bounded_shutdown() {
    use std::sync::Condvar;

    struct GatedDnsResolver {
        entered: Arc<(Mutex<usize>, Condvar)>,
        release: Arc<(Mutex<bool>, Condvar)>,
        total_calls: Arc<AtomicUsize>,
    }

    impl DnsResolver for GatedDnsResolver {
        fn resolve_bounded(
            &self,
            _host: &str,
            _port: u16,
            _max_raw: usize,
        ) -> Result<Vec<IpAddr>, AiDnsError> {
            self.total_calls.fetch_add(1, Ordering::SeqCst);
            {
                let (lock, cv) = &*self.entered;
                let mut n = lock.lock().unwrap();
                *n += 1;
                cv.notify_all();
            }
            {
                let (lock, cv) = &*self.release;
                let mut go = lock.lock().unwrap();
                while !*go {
                    go = cv.wait(go).unwrap();
                }
            }
            Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
        }
    }

    let entered = Arc::new((Mutex::new(0usize), Condvar::new()));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let total_calls = Arc::new(AtomicUsize::new(0));
    let resolver = Arc::new(GatedDnsResolver {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        total_calls: Arc::clone(&total_calls),
    });

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);

    let provider = OpenAiCompatProvider::new()
        .with_dns_resolver(resolver)
        .with_test_timeout_overrides_ms(Some(80), Some(200), Some(200), Some(400));
    let url = validate_and_normalize_base_url("http://localhost:11434/v1").unwrap();
    let cancel = AtomicBool::new(false);

    // 1. Exhaust AI_MAX_DNS_WORKERS (2) by timing out two callers while DNS threads stay stalled.
    for _ in 0..AI_MAX_DNS_WORKERS {
        let res =
            provider.resolve_and_classify_endpoint(&proc_rt, &url, AiTimeouts::default(), &cancel);
        assert_eq!(res, Err(AiClientError::ConnectTimeout));
    }
    {
        let (lock, cv) = &*entered;
        let mut n = lock.lock().unwrap();
        while *n < AI_MAX_DNS_WORKERS {
            n = cv.wait(n).unwrap();
        }
    }
    assert_eq!(proc_rt.tracked_dns_worker_count(), AI_MAX_DNS_WORKERS);
    assert_eq!(
        proc_rt
            .runtime()
            .lock()
            .unwrap()
            .dns_workers_reserved_bytes(),
        AI_MAX_DNS_WORKERS * AI_DNS_WORKER_RESERVE_BYTES
    );

    // 2. Repeated subsequent DNS requests MUST fail with DnsWorkerBusy and NOT spawn more threads.
    let calls_at_cap = total_calls.load(Ordering::SeqCst);
    for _ in 0..3 {
        let res =
            provider.resolve_and_classify_endpoint(&proc_rt, &url, AiTimeouts::default(), &cancel);
        assert_eq!(
            res,
            Err(AiClientError::Runtime(AiRuntimeError::DnsWorkerBusy {
                max: AI_MAX_DNS_WORKERS
            }))
        );
    }
    assert_eq!(total_calls.load(Ordering::SeqCst), calls_at_cap);
    assert_eq!(proc_rt.tracked_dns_worker_count(), AI_MAX_DNS_WORKERS);

    // 3. §4.3: Unregistered request_id and duplicate worker spawn MUST be rejected.
    assert_eq!(
        proc_rt.spawn_tracked_worker(999_999, |_rt, _lease| {}),
        Err(AiRuntimeError::NotFound)
    );
    let profile =
        AiConnectionProfile::new("dup", "Local", "http://127.0.0.1:11434", "m", false).unwrap();
    let binding = sample_binding();
    let now = Instant::now();
    let req_id = {
        let mut rt = proc_rt.runtime().lock().unwrap();
        let id = rt
            .prepare_pending_approval(
                AiPrepareRequestSpec {
                    window_id: 1,
                    profile: &profile,
                    verified_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
                    endpoint_class: AiEndpointClass::Loopback,
                    system_prompt: "",
                    user_instruction: "",
                    target_text: "hi",
                    temperature_millis: None,
                    max_tokens: None,
                    target_binding: &binding,
                    approval_ttl: Duration::from_secs(60),
                },
                now,
            )
            .unwrap();
        let d = rt.pending_snapshot(id).unwrap().snapshot_digest();
        rt.approve_and_enqueue(id, d, now).unwrap();
        rt.start_next_queued(now).unwrap().unwrap().0
    };
    let w_barrier = Arc::new(Barrier::new(2));
    let wb = Arc::clone(&w_barrier);
    proc_rt
        .spawn_tracked_worker(req_id, move |_rt, lease| {
            wb.wait();
            lease.mark_completed_ok();
        })
        .unwrap();
    assert_eq!(
        proc_rt.spawn_tracked_worker(req_id, |_rt, _lease| {}),
        Err(AiRuntimeError::DuplicateWorker)
    );
    w_barrier.wait();

    // 4. Bounded shutdown MUST NOT hang forever on stalled OS DNS threads, and MUST block new DNS.
    let t0 = Instant::now();
    let report = proc_rt.shutdown_with_timeout(Duration::from_millis(120));
    assert!(t0.elapsed() < Duration::from_secs(1));
    assert_eq!(report.remaining_dns_workers, AI_MAX_DNS_WORKERS);
    assert_eq!(
        provider.resolve_and_classify_endpoint(&proc_rt, &url, AiTimeouts::default(), &cancel),
        Err(AiClientError::Runtime(AiRuntimeError::ShuttingDown))
    );

    // 5. Release stalled DNS threads and verify full slot & reservation recovery to 0 B.
    {
        let (lock, cv) = &*release;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let final_report = proc_rt.shutdown_with_timeout(Duration::from_secs(2));
    assert_eq!(final_report.remaining_dns_workers, 0);
    assert_eq!(proc_rt.tracked_dns_worker_count(), 0);
    assert_eq!(
        proc_rt
            .runtime()
            .lock()
            .unwrap()
            .dns_workers_reserved_bytes(),
        0
    );
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
}

#[test]
fn r2_h03_models_and_recv_buffer_exact_capacity_coexistence_and_8mib_bounds() {
    // 1. BoundedRecvBuffer: exact max accepted with zero doubling reallocation; +1 B rejected.
    let mut recv = BoundedRecvBuffer::new(1024);
    assert_eq!(recv.capacity(), 1024);
    recv.extend_checked(&[b'a'; 1024]).unwrap();
    assert_eq!(recv.capacity(), 1024);
    assert_eq!(
        recv.extend_checked(b"b"),
        Err(AiProtocolError::BodyTooLarge {
            actual: 1025,
            max: 1024
        })
    );

    // 2. /v1/models exact 256 KiB body OK, 256 KiB + 1 B rejected.
    let prefix = b"{\"data\":[{\"id\":\"m1\"}],\"pad\":\"";
    let suffix = b"\"}";
    let pad_exact = AI_MODELS_MAX_BODY_BYTES - prefix.len() - suffix.len();
    let mut exact_body = Vec::with_capacity(AI_MODELS_MAX_BODY_BYTES);
    exact_body.extend_from_slice(prefix);
    exact_body.resize(prefix.len() + pad_exact, b'x');
    exact_body.extend_from_slice(suffix);
    assert_eq!(exact_body.len(), AI_MODELS_MAX_BODY_BYTES);
    // Single string > 128 KiB would hit JsonStringTooLong, so use two <= 128 KiB pad fields.
    let prefix2 = b"{\"data\":[{\"id\":\"m1\"}],\"a\":\"";
    let mid2 = b"\",\"b\":\"";
    let suffix2 = b"\"}";
    let rem = AI_MODELS_MAX_BODY_BYTES - prefix2.len() - mid2.len() - suffix2.len();
    let half = rem / 2;
    let mut exact_valid = Vec::with_capacity(AI_MODELS_MAX_BODY_BYTES);
    exact_valid.extend_from_slice(prefix2);
    exact_valid.resize(exact_valid.len() + half, b'a');
    exact_valid.extend_from_slice(mid2);
    exact_valid.resize(exact_valid.len() + (rem - half), b'b');
    exact_valid.extend_from_slice(suffix2);
    assert_eq!(exact_valid.len(), AI_MODELS_MAX_BODY_BYTES);
    assert_eq!(parse_models_response(&exact_valid).unwrap(), vec!["m1"]);

    let mut over_by_one = exact_valid;
    over_by_one.push(b' ');
    assert_eq!(
        parse_models_response(&over_by_one),
        Err(AiProtocolError::BodyTooLarge {
            actual: AI_MODELS_MAX_BODY_BYTES + 1,
            max: AI_MODELS_MAX_BODY_BYTES
        })
    );

    // 3. When remaining 8 MiB budget < AI_MODELS_INFLIGHT_RESERVE_BYTES, models fetch is rejected
    //    BEFORE any HTTP request is sent.
    let server = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let body = r#"{"data":[{"id":"m1"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        })
    });
    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    let mut diffs = 0usize;
    {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.set_ai_enabled(true);
        while rt.available_budget_bytes() >= AI_MODELS_INFLIGHT_RESERVE_BYTES {
            if rt.reserve_diff_budget().is_ok() {
                diffs += 1;
            } else {
                break;
            }
        }
        assert!(rt.available_budget_bytes() < AI_MODELS_INFLIGHT_RESERVE_BYTES);
    }
    let profile =
        AiConnectionProfile::new("r2h03", "Local", &server.base_url(), "m", false).unwrap();
    let creds = InMemoryCredentialStore::new();
    let provider = OpenAiCompatProvider::new();
    assert!(matches!(
        provider.fetch_models_managed(&proc_rt, &profile, &creds),
        Err(AiClientError::Runtime(
            AiRuntimeError::BudgetExceeded { .. }
        ))
    ));
    assert_eq!(server.requests(), 0);
    {
        let mut rt = proc_rt.runtime().lock().unwrap();
        for _ in 0..diffs {
            rt.release_diff_budget();
        }
        assert_eq!(rt.dynamic_reserved_bytes(), 0);
    }

    // 4. SSE parser buffer capacities stay bounded (never double past configured caps).
    let mut sse = BoundedSseParser::new(AI_MAX_OUTPUT_BYTES);
    let chunk_text = "x".repeat(4096);
    let event = format!(
        "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{chunk_text}\"}},\"finish_reason\":null}}]}}\n\n"
    );
    for _ in 0..32 {
        sse.feed_chunk(event.as_bytes()).unwrap();
    }
    assert!(sse.owned_buffer_capacity_bytes() <= AI_MAX_OUTPUT_BYTES + 2 * 64 * 1024);
}

#[test]
fn r2_v01_post_validation_serde_bounded_choices_and_streaming_models_limits() {
    // 1. Multi-element `choices` array (20 elements with large content in choices[1..]):
    //    FirstOnlySeq Visitor materializes ONLY choices[0] and skips choices[1..] via IgnoredAny.
    let pad_4k = "z".repeat(4096);
    let mut choices_json = String::from(
        "{\"choices\":[{\"message\":{\"content\":\"first-only\"},\"finish_reason\":\"stop\"}",
    );
    for _ in 0..20 {
        choices_json.push_str(&format!(
            ",{{\"message\":{{\"content\":\"{pad_4k}\"}},\"finish_reason\":\"stop\"}}"
        ));
    }
    choices_json.push_str("]}");
    let parsed = parse_chat_completion_non_stream(choices_json.as_bytes(), AI_MAX_OUTPUT_BYTES)
        .expect("choices[1..] skipped without exceeding output budget");
    assert_eq!(parsed.content, "first-only");

    // 2. /v1/models exceeding 256 items rejected in real time during deserialization.
    let mut models_257 = String::from("{\"data\":[");
    for i in 0..=AI_MODELS_MAX_COUNT {
        if i > 0 {
            models_257.push(',');
        }
        models_257.push_str(&format!("{{\"id\":\"m{i}\"}}"));
    }
    models_257.push_str("]}");
    assert_eq!(
        parse_models_response(models_257.as_bytes()),
        Err(AiProtocolError::JsonArrayElementsExceeded {
            max: AI_JSON_MAX_ARRAY_ELEMENTS
        })
    );

    // 3. /v1/models exceeding 64 KiB total string bytes (e.g. 256 * 256 B + 1? Use 256 * 257 -> name cap,
    //    or 256 models where 255 * 256 B + 256 B = 65,536 B exact OK, and 256 models with 256 B + extra fails).
    //    Actually 256 * 256 B = 65,536 B = exact 64 KiB; 257th model exceeds count, while 256 models
    //    with valid <= 256 B names fits in 64 KiB. Test single 257-byte model name => ModelsLimitExceeded.
    let name_257 = "a".repeat(257);
    let bad_model = format!("{{\"data\":[{{\"id\":\"{name_257}\"}}]}}");
    assert_eq!(
        parse_models_response(bad_model.as_bytes()),
        Err(AiProtocolError::ModelsLimitExceeded)
    );
}

// ============================================================================
// Phase 8-5-2-R3 Dedicated Regression Tests (R3-H01, R3-M01, R3-M02)
// ============================================================================

#[test]
fn r3_h01_fixed_json_arena_pre_allocation_zero_realloc_and_models_no_double_count() {
    // 1. Normal bounded JSON: fixed pre-allocated arena <= 128 KiB, 0 reallocations, 0 final used.
    let stats = validate_bounded_json_with_stats(
        br#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#,
        AI_JSON_PARSE_WORK_BUDGET_BYTES,
    )
    .unwrap();
    assert!(stats.allocated_capacity_bytes <= AI_JSON_PARSE_WORK_BUDGET_BYTES);
    assert!(stats.peak_used_bytes <= AI_JSON_PARSE_WORK_BUDGET_BYTES);
    assert_eq!(stats.final_used_bytes, 0);
    assert_eq!(stats.reallocations, 0);

    // 2. Many short keys across nested levels: 0 reallocations, complete reclamation.
    let mut nested_short = String::new();
    for level in 0..8 {
        nested_short.push('{');
        for k in 0..16 {
            nested_short.push_str(&format!("\"l{level}k{k}\":1,"));
        }
        nested_short.push_str("\"next\":");
    }
    nested_short.push('0');
    for _ in 0..8 {
        nested_short.push('}');
    }
    let st_short =
        validate_bounded_json_with_stats(nested_short.as_bytes(), AI_JSON_PARSE_WORK_BUDGET_BYTES)
            .unwrap();
    assert!(st_short.allocated_capacity_bytes <= AI_JSON_PARSE_WORK_BUDGET_BYTES);
    assert_eq!(st_short.reallocations, 0);
    assert_eq!(st_short.final_used_bytes, 0);

    // 3. Exact key-bytes arena capacity OK, +1 B rejected BEFORE writing/allocating.
    let exact_key = "k".repeat(AI_JSON_ARENA_KEY_BYTES_CAP);
    let exact_json = format!("{{\"{exact_key}\":1}}");
    let st_exact =
        validate_bounded_json_with_stats(exact_json.as_bytes(), AI_JSON_PARSE_WORK_BUDGET_BYTES)
            .unwrap();
    assert!(st_exact.allocated_capacity_bytes <= AI_JSON_PARSE_WORK_BUDGET_BYTES);
    assert_eq!(st_exact.reallocations, 0);
    assert_eq!(st_exact.final_used_bytes, 0);

    let over_key = "k".repeat(AI_JSON_ARENA_KEY_BYTES_CAP + 1);
    let over_json = format!("{{\"{over_key}\":1}}");
    assert_eq!(
        validate_bounded_json(over_json.as_bytes()),
        Err(AiProtocolError::JsonParseBudgetExceeded {
            max: AI_JSON_PARSE_WORK_BUDGET_BYTES
        })
    );

    // 4. Unicode-escape duplicate key & unknown-field duplicate key rejected by exact byte compare.
    assert_eq!(
        validate_bounded_json(br#"{"\u0061":1,"a":2}"#),
        Err(AiProtocolError::JsonDuplicateKey)
    );
    assert_eq!(
        validate_bounded_json(r#"{"unknown":{"\u3042":1,"あ":2}}"#.as_bytes()),
        Err(AiProtocolError::JsonDuplicateKey)
    );

    // 5. §3.3: Transferring models in-flight reservation into cache at near-8-MiB usage MUST NOT
    //    double-count `new_actual_bytes` or exceed `AI_RUNTIME_MAX_BUDGET_BYTES`.
    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    let mut diffs = 0usize;
    {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.set_ai_enabled(true);
        // Reserve diff budgets leaving just enough for AI_MODELS_INFLIGHT_RESERVE_BYTES (604 KiB).
        while rt.available_budget_bytes() >= AI_MODELS_INFLIGHT_RESERVE_BYTES + AI_DIFF_BUDGET_BYTES
        {
            rt.reserve_diff_budget().unwrap();
            diffs += 1;
        }
    }
    let lease = proc_rt.begin_models_fetch("m-nodbl").unwrap();
    let models: Vec<String> = (0..64)
        .map(|i| format!("model-name-{i:04}-payload"))
        .collect();
    assert_eq!(lease.finish(Ok(models)), ModelsApplyOutcome::Applied);
    {
        let mut rt = proc_rt.runtime().lock().unwrap();
        assert!(
            rt.peak_reserved_bytes() <= AI_RUNTIME_MAX_BUDGET_BYTES,
            "peak {} must never exceed 8 MiB",
            rt.peak_reserved_bytes()
        );
        rt.clear_cached_models();
        for _ in 0..diffs {
            rt.release_diff_budget();
        }
        assert_eq!(rt.dynamic_reserved_bytes(), 0);
    }
}

#[test]
fn r3_m01_shutdown_and_worker_admission_linearized_race() {
    // 1. Concurrent race: chat worker spawn vs shutdown_with_timeout across 10 synchronized iterations.
    for _ in 0..10 {
        let proc_rt = AiProcessRuntime::new_isolated_for_test();
        let profile =
            AiConnectionProfile::new("race", "Local", "http://127.0.0.1:11434", "m", false)
                .unwrap();
        let binding = sample_binding();
        let now = Instant::now();
        let req_id = {
            let mut rt = proc_rt.runtime().lock().unwrap();
            rt.set_ai_enabled(true);
            let id = rt
                .prepare_pending_approval(
                    AiPrepareRequestSpec {
                        window_id: 1,
                        profile: &profile,
                        verified_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
                        endpoint_class: AiEndpointClass::Loopback,
                        system_prompt: "",
                        user_instruction: "",
                        target_text: "hi",
                        temperature_millis: None,
                        max_tokens: None,
                        target_binding: &binding,
                        approval_ttl: Duration::from_secs(60),
                    },
                    now,
                )
                .unwrap();
            let d = rt.pending_snapshot(id).unwrap().snapshot_digest();
            rt.approve_and_enqueue(id, d, now).unwrap();
            rt.start_next_queued(now).unwrap().unwrap().0
        };

        let barrier = Arc::new(Barrier::new(3));
        let b1 = Arc::clone(&barrier);
        let p1 = Arc::clone(&proc_rt);
        let t_spawn = std::thread::spawn(move || {
            b1.wait();
            p1.spawn_tracked_worker(req_id, |_rt, lease| {
                lease.mark_completed_ok();
            })
        });

        let b2 = Arc::clone(&barrier);
        let p2 = Arc::clone(&proc_rt);
        let t_models = std::thread::spawn(move || {
            b2.wait();
            match p2.begin_models_fetch("race") {
                Ok(lease) => {
                    let _ = lease.finish(Err(()));
                    Ok(())
                }
                Err(e) => Err(e),
            }
        });

        let p3 = Arc::clone(&proc_rt);
        barrier.wait();
        let rep = p3.shutdown_with_timeout(Duration::from_secs(2));
        let spawn_res = t_spawn.join().unwrap();
        let models_res = t_models.join().unwrap();

        if models_res.is_err() {
            assert_eq!(models_res, Err(AiRuntimeError::ShuttingDown));
        }
        // If chat spawn lost to shutdown, release the unspawned active request reservation.
        if spawn_res.is_err() {
            assert_eq!(spawn_res, Err(AiRuntimeError::ShuttingDown));
            proc_rt.runtime().lock().unwrap().release_finished(req_id);
        }
        let final_rep = proc_rt.shutdown_with_timeout(Duration::from_secs(2));
        assert!(final_rep.all_finished());
        let _ = rep;
        assert_eq!(
            proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
            0
        );
    }

    // 2. Concurrent DNS admission + simultaneous duplicate shutdown calls are strictly linearized.
    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
    let url = validate_and_normalize_base_url("http://127.0.0.1:11434/v1").unwrap();
    let provider = OpenAiCompatProvider::new();
    let cancel = AtomicBool::new(false);

    let b = Arc::new(Barrier::new(2));
    let b1 = Arc::clone(&b);
    let p1 = Arc::clone(&proc_rt);
    let h_sd = std::thread::spawn(move || {
        b1.wait();
        p1.shutdown_with_timeout(Duration::from_secs(2))
    });
    b.wait();
    let r1 = proc_rt.shutdown_with_timeout(Duration::from_secs(2));
    let r2 = h_sd.join().unwrap();
    assert!(r1.all_finished() && r2.all_finished());

    // After shutdown, ALL three admission paths MUST fail with ShuttingDown.
    assert_eq!(
        proc_rt.begin_models_fetch("after").err(),
        Some(AiRuntimeError::ShuttingDown)
    );
    assert_eq!(
        proc_rt.spawn_tracked_worker(1, |_rt, _l| {}),
        Err(AiRuntimeError::ShuttingDown)
    );
    assert_eq!(
        provider.resolve_and_classify_endpoint(&proc_rt, &url, AiTimeouts::default(), &cancel),
        Err(AiClientError::Runtime(AiRuntimeError::ShuttingDown))
    );
}

#[test]
fn r3_m02_models_fetch_tracked_in_shutdown_and_timeout_reservation_preserved() {
    use std::sync::Condvar;

    // Case A: Live /v1/models HTTP fetch is cancelled by shutdown_with_timeout and waited to completion
    // (0 chat workers, DNS already finished, ONLY models fetch remaining).
    let gate_a = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let gate_a_srv = Arc::clone(&gate_a);
    let server = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), move |_req, mut s| {
        let g = Arc::clone(&gate_a_srv);
        Box::pin(async move {
            let hdr =
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 29\r\n\r\n";
            let _ = s.write_all(hdr.as_bytes()).await;
            let _ = s.flush().await;
            {
                let (lock, cv) = &*g;
                let mut st = lock.lock().unwrap();
                st.0 = true;
                cv.notify_all();
                while !st.1 {
                    st = cv.wait(st).unwrap();
                }
            }
        })
    });

    let proc_a = AiProcessRuntime::new_isolated_for_test();
    proc_a.runtime().lock().unwrap().set_ai_enabled(true);
    let profile =
        AiConnectionProfile::new("m02a", "Local", &server.base_url(), "m", false).unwrap();
    let creds = Arc::new(InMemoryCredentialStore::new());
    let pa = Arc::clone(&proc_a);
    let prof_a = profile.clone();
    let ca = Arc::clone(&creds);
    let h_fetch = std::thread::spawn(move || {
        let prov = OpenAiCompatProvider::new();
        prov.fetch_models_managed(&pa, &prof_a, ca.as_ref())
    });

    {
        let (lock, cv) = &*gate_a;
        let mut st = lock.lock().unwrap();
        while !st.0 {
            st = cv.wait(st).unwrap();
        }
    }

    // Shutdown signals cancellation -> HTTP body read exits with Cancelled -> lease releases -> all_finished().
    let rep_a = proc_a.shutdown_with_timeout(Duration::from_secs(2));
    assert!(!rep_a.remaining_models_fetch);
    assert!(rep_a.all_finished());
    {
        let (lock, cv) = &*gate_a;
        lock.lock().unwrap().1 = true;
        cv.notify_all();
    }
    assert_eq!(h_fetch.join().unwrap(), Err(AiClientError::Cancelled));
    assert!(proc_a.runtime().lock().unwrap().cached_models().is_empty());
    assert_eq!(proc_a.runtime().lock().unwrap().dynamic_reserved_bytes(), 0);

    // Case B: Models fetch stays held past shutdown max_wait -> remaining_models_fetch == true,
    // reservation MUST stay held on timeout, delayed completion discards stale cache & frees once.
    let proc_b = AiProcessRuntime::new_isolated_for_test();
    proc_b.runtime().lock().unwrap().set_ai_enabled(true);
    let lease_b = proc_b.begin_models_fetch("m02b").unwrap();
    let cancel_b = Arc::clone(lease_b.cancel_flag());

    let rep_b_timeout = proc_b.shutdown_with_timeout(Duration::from_millis(80));
    assert!(
        cancel_b.load(Ordering::SeqCst),
        "shutdown must signal cancel_flag"
    );
    assert!(rep_b_timeout.remaining_models_fetch);
    assert!(!rep_b_timeout.all_finished());
    assert_eq!(
        proc_b
            .runtime()
            .lock()
            .unwrap()
            .models_inflight_reserved_bytes(),
        AI_MODELS_INFLIGHT_RESERVE_BYTES,
        "shutdown timeout MUST NOT force-release in-flight models reservation"
    );
    assert_eq!(
        proc_b.begin_models_fetch("m02b-new").err(),
        Some(AiRuntimeError::ShuttingDown)
    );

    // Delayed completion discards stale result without populating cache and frees reservation once.
    assert_eq!(
        lease_b.finish(Ok(vec!["late-model".to_owned()])),
        ModelsApplyOutcome::StaleDiscarded
    );
    let rep_b_done = proc_b.shutdown_with_timeout(Duration::from_millis(100));
    assert!(!rep_b_done.remaining_models_fetch);
    assert!(rep_b_done.all_finished());
    assert!(proc_b.runtime().lock().unwrap().cached_models().is_empty());
    assert_eq!(proc_b.runtime().lock().unwrap().dynamic_reserved_bytes(), 0);
}

// ============================================================================
// Phase 8-5-3 Regression Tests (8 Features, Safe Apply 14 Gates, Security,
// Multi-window Shared Runtime, Settings, NB-03 DNS/Shutdown Race)
// ============================================================================

type MockEchoServerHandle = (
    SocketAddr,
    Arc<AtomicUsize>,
    Arc<Mutex<Vec<Vec<u8>>>>,
    Arc<AtomicBool>,
);

fn spawn_p8_5_3_echo_mock_server(response_body: String) -> MockEchoServerHandle {
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = std_listener.local_addr().expect("local addr");
    std_listener.set_nonblocking(true).expect("nonblocking");
    let hits = Arc::new(AtomicUsize::new(0));
    let bodies: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));

    let hits_c = Arc::clone(&hits);
    let bodies_c = Arc::clone(&bodies);
    let stop_c = Arc::clone(&stop);

    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");
        rt.block_on(async move {
            let listener = TcpListener::from_std(std_listener).expect("tokio listener");
            while !stop_c.load(Ordering::SeqCst) {
                match tokio::time::timeout(Duration::from_millis(50), listener.accept()).await {
                    Ok(Ok((mut socket, _))) => {
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let mut content_len: Option<usize> = None;
                        let mut header_end: Option<usize> = None;
                        loop {
                            match tokio::time::timeout(
                                Duration::from_millis(200),
                                socket.read(&mut tmp),
                            )
                            .await
                            {
                                Ok(Ok(0)) | Err(_) => break,
                                Ok(Ok(n)) => {
                                    buf.extend_from_slice(&tmp[..n]);
                                    if header_end.is_none()
                                        && let Some(pos) =
                                            buf.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        header_end = Some(pos + 4);
                                        let hdr = String::from_utf8_lossy(&buf[..pos]);
                                        for line in hdr.lines() {
                                            if let Some((k, v)) = line.split_once(':')
                                                && k.eq_ignore_ascii_case("content-length")
                                            {
                                                content_len = v.trim().parse::<usize>().ok();
                                            }
                                        }
                                    }
                                    if let (Some(hend), Some(clen)) = (header_end, content_len)
                                        && buf.len() >= hend + clen
                                    {
                                        break;
                                    }
                                    if header_end.is_some() && content_len.is_none() {
                                        break;
                                    }
                                }
                                Ok(Err(_)) => break,
                            }
                        }
                        if !buf.is_empty() {
                            hits_c.fetch_add(1, Ordering::SeqCst);
                        }
                        if let Some(hend) = header_end {
                            let body = buf[hend..].to_vec();
                            bodies_c.lock().unwrap().push(body);
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                response_body.len(),
                                response_body
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                        }
                        let _ = socket.shutdown().await;
                    }
                    _ => continue,
                }
            }
        });
    });

    (addr, hits, bodies, stop)
}

#[test]
fn p8_5_3_all_8_features_prompt_building_localization_and_mock_e2e() {
    use crate::ai_features::{
        AiFeatureError, AiFeatureKind, AiFeatureOptions, AiInputScope, AiUiLanguage,
        AiWindowController, build_feature_messages, extract_target_text_and_binding,
    };
    use crate::{App, CommandArgs, CommandId, Mode};
    use momiji_core::{BytePos, Selection};

    // 1. All 8 features have distinct non-empty JA & EN labels.
    assert_eq!(AiFeatureKind::ALL.len(), 8);
    let mut ja_set = std::collections::BTreeSet::new();
    let mut en_set = std::collections::BTreeSet::new();
    for feat in AiFeatureKind::ALL {
        assert!(!feat.label_ja().is_empty());
        assert!(!feat.label_en().is_empty());
        assert!(ja_set.insert(feat.label_ja()));
        assert!(en_set.insert(feat.label_en()));
    }

    // 2. Negative input validation across features.
    let empty_opts = AiFeatureOptions::default();
    assert_eq!(
        build_feature_messages(
            AiFeatureKind::Summarize,
            "",
            &empty_opts,
            AiUiLanguage::Japanese,
            AI_MAX_INPUT_BYTES,
        ),
        Err(AiFeatureError::EmptySelection)
    );
    assert_eq!(
        build_feature_messages(
            AiFeatureKind::CustomInstruction,
            "hello",
            &empty_opts,
            AiUiLanguage::English,
            AI_MAX_INPUT_BYTES,
        ),
        Err(AiFeatureError::EmptyCustomInstruction)
    );
    let full_doc_opts = AiFeatureOptions {
        scope: AiInputScope::ExplicitFullDocument,
        ..Default::default()
    };
    assert_eq!(
        build_feature_messages(
            AiFeatureKind::Rewrite,
            "hello",
            &full_doc_opts,
            AiUiLanguage::Japanese,
            AI_MAX_INPUT_BYTES,
        ),
        Err(AiFeatureError::FullDocumentNotAllowedForFeature)
    );
    let oversized = "a".repeat(AI_MAX_INPUT_BYTES + 1);
    assert!(matches!(
        build_feature_messages(
            AiFeatureKind::Proofread,
            &oversized,
            &empty_opts,
            AiUiLanguage::Japanese,
            AI_MAX_INPUT_BYTES,
        ),
        Err(AiFeatureError::InputTooLarge { .. })
    ));

    // 3. E2E mock HTTP test for ALL 8 features through the single approved pipeline.
    let resp_json =
        r#"{"choices":[{"message":{"content":"提案結果テキスト"},"finish_reason":"stop"}]}"#
            .to_owned();
    let (addr, hits, bodies, stop) = spawn_p8_5_3_echo_mock_server(resp_json);

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
    let profile = AiConnectionProfile::new(
        "p853-local",
        "Local Mock",
        &format!("http://127.0.0.1:{}/v1", addr.port()),
        "mock-model",
        false,
    )
    .expect("valid profile")
    .with_stream(false);

    let (resolver, _) = CountingDnsResolver::new(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    let provider = OpenAiCompatProvider::new().with_dns_resolver(resolver);
    let cred_store = InMemoryCredentialStore::default();

    let mut app = App::new();
    let doc = app
        .create_document("これは日本語のテスト文章です。\n二行目です。")
        .expect("doc");
    let view = app.add_view(doc, Mode::Text).expect("view");
    let snap = app.snapshot(view).expect("snap");
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(snap.byte_len()),
        }]),
    )
    .expect("select all");

    let mut ctrl = AiWindowController::new(1);
    for (idx, feat) in AiFeatureKind::ALL.into_iter().enumerate() {
        let mut opts = AiFeatureOptions::default();
        if feat == AiFeatureKind::CustomInstruction {
            opts.custom_instruction = "箇条書きにしてください".to_owned();
        }
        let (target_text, binding, l0, l1) =
            extract_target_text_and_binding(&app, view, opts.scope).expect("extract");
        let req_id = ctrl
            .stage_pending_approval(
                &proc_rt,
                &profile,
                feat,
                &opts,
                target_text,
                binding.clone(),
                l0,
                l1,
                vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                AiEndpointClass::Loopback,
                AiUiLanguage::Japanese,
            )
            .expect("stage approval");

        // Before explicit approval, zero new HTTP requests are sent for this feature.
        assert_eq!(hits.load(Ordering::SeqCst), idx);

        let approval = ctrl.pending_approval.clone().expect("pending");
        let cancel_flag = {
            let mut rt = proc_rt.runtime().lock().unwrap();
            rt.approve_and_enqueue(req_id, approval.snapshot_digest, Instant::now())
                .expect("approve");
            rt.start_next_queued(Instant::now())
                .expect("start")
                .expect("dequeued")
                .1
        };

        let live = {
            let rt = proc_rt.runtime().lock().unwrap();
            AiLiveVerificationContext {
                ai_enabled: true,
                ai_enable_generation: rt.ai_enable_generation(),
                profile_id: profile.id.clone(),
                profile_generation: rt.profile_generation(),
                credential_generation: rt.credential_generation(),
                model: profile.model.clone(),
                normalized_url: profile.base_url.chat_completions_url(),
                target_binding: binding,
            }
        };

        let parsed = provider
            .execute_approved_chat_completion(
                &proc_rt,
                req_id,
                &|| live.clone(),
                &cred_store,
                &cancel_flag,
            )
            .expect("chat completion");
        assert_eq!(parsed.content, "提案結果テキスト");
        assert_eq!(parsed.finish_reason, "stop");

        // Release finished slot after worker completion.
        {
            let mut rt = proc_rt.runtime().lock().unwrap();
            assert!(rt.mark_worker_finishing(req_id, true));
            assert!(rt.release_finished(req_id));
        }

        // Exact sent HTTP body SHA-256 matches the approved snapshot's digest.
        let sent_body = bodies.lock().unwrap()[idx].clone();
        let sent_hex = crate::ai_features::hex_encode_32(&sha256_bytes(&sent_body));
        assert_eq!(sent_hex, approval.exact_body_sha256_hex);
    }

    assert_eq!(hits.load(Ordering::SeqCst), 8);
    ctrl.on_window_closed(&proc_rt);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn p8_5_3_proposal_diff_apply_undo_redo_multibyte_encoding_and_eol() {
    use crate::ai_features::{
        AiApplyRefusalReason, AiFeatureKind, AiInputScope, AiLiveApplySnapshot, AiProposalRecord,
        apply_proposal_safely, compute_ai_proposal_diff, extract_target_text_and_binding,
    };
    use crate::{App, CommandArgs, CommandId, Mode, SaveStatus};
    use momiji_core::{BytePos, Selection};
    use momiji_storage::Encoding;

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);

    // 1. Mixed EOL (\r\n and \n) + Japanese multibyte text; select ONLY the middle line.
    let initial = "先頭行\r\n日本語の元テキスト😀\n最終行\r\n";
    let sel_start = "先頭行\r\n".len();
    let sel_end = sel_start + "日本語の元テキスト😀".len();

    let mut app = App::new();
    let doc = app.create_document(initial).expect("doc");
    let view = app.add_view(doc, Mode::Text).expect("view");
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(sel_start),
            head: BytePos(sel_end),
        }]),
    )
    .expect("select middle");

    let (source_text, binding, _, _) =
        extract_target_text_and_binding(&app, view, AiInputScope::Selection).expect("extract");
    assert_eq!(source_text, "日本語の元テキスト😀");

    // 2. Background diff under pre-reserved 512 KiB budget releases back to 0 dynamic charge.
    let proposed = "校正済みの日本語テキスト✨".to_owned();
    let diff =
        compute_ai_proposal_diff(proc_rt.runtime(), &source_text, &proposed, None).expect("diff");
    assert!(diff.is_complete());
    assert!(!diff.lines.is_empty());
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );

    let (ai_gen, prof_gen) = {
        let rt = proc_rt.runtime().lock().unwrap();
        (rt.ai_enable_generation(), rt.profile_generation())
    };
    let proposal = AiProposalRecord {
        request_id: 1,
        proposal_id: 1,
        feature: AiFeatureKind::Proofread,
        profile_id: "local-1".to_owned(),
        ai_enable_generation: ai_gen,
        profile_generation: prof_gen,
        save_path_generation: binding.save_path_gen,
        target_binding: binding,
        source_text: AiBudgetedStr::from_string_checked(proc_rt.runtime(), source_text)
            .expect("source"),
        proposed_text: AiBudgetedStr::from_string_checked(proc_rt.runtime(), proposed.clone())
            .expect("proposed"),
        completed_normally: true,
        superseded: false,
        diff_view: Some(AiBudgeted::new(
            diff,
            AiBudgetLease::acquire(proc_rt.runtime(), 1024).expect("diff lease"),
        )),
        applied: false,
        _budget_lease: None,
    };
    let live = AiLiveApplySnapshot {
        ai_enabled: true,
        ai_enable_generation: ai_gen,
        profile_generation: prof_gen,
        has_external_conflict: false,
        ime_composing: false,
    };

    // 3. Apply safely -> single Undo/Redo round-trip, outside text & mixed EOL untouched, no autosave.
    apply_proposal_safely(&mut app, view, &proposal, live).expect("apply ok");
    let after = app.snapshot(view).expect("snap");
    let after_text = after
        .text(BytePos(0)..BytePos(after.byte_len()))
        .expect("text");
    assert_eq!(
        after_text,
        "先頭行\r\n校正済みの日本語テキスト✨\n最終行\r\n"
    );
    let vs = app.view_state(view).expect("vs");
    assert!(vs.dirty);
    assert_eq!(vs.save, SaveStatus::Unnamed);

    // Single Undo restores exact initial bytes.
    app.dispatch(view, CommandId::Undo, CommandArgs::None)
        .expect("undo");
    let undone = app.snapshot(view).expect("snap");
    assert_eq!(
        undone
            .text(BytePos(0)..BytePos(undone.byte_len()))
            .expect("text"),
        initial
    );
    // Single Redo restores applied bytes.
    app.dispatch(view, CommandId::Redo, CommandArgs::None)
        .expect("redo");
    let redone = app.snapshot(view).expect("snap");
    assert_eq!(
        redone
            .text(BytePos(0)..BytePos(redone.byte_len()))
            .expect("text"),
        "先頭行\r\n校正済みの日本語テキスト✨\n最終行\r\n"
    );

    // 4. Shift_JIS encoding check: unencodable emoji MUST be refused without silent UTF-8 conversion.
    let tmp_root = std::env::var_os("MOMIJI_TEST_TMPDIR")
        .or_else(|| std::env::var_os("TMPDIR"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let tmp_dir = tmp_root.join(format!("momiji-p853-sjis-{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).expect("mkdir");
    let sjis_path = tmp_dir.join("sample_sjis.txt");
    let sjis_bytes =
        momiji_storage::encode("日本語テスト", Encoding::ShiftJis, false, None).expect("sjis");
    std::fs::write(&sjis_path, &sjis_bytes).expect("write sjis");

    let opened =
        crate::OpenDocument::load(&sjis_path, Some(Encoding::ShiftJis)).expect("open sjis");
    let sjis_doc = app.attach_opened(opened).expect("attach");
    let sjis_view = app.add_view(sjis_doc, Mode::Text).expect("sjis view");
    assert_eq!(
        app.file_info(sjis_view).expect("info").encoding,
        Encoding::ShiftJis
    );
    let sjis_snap = app.snapshot(sjis_view).expect("snap");
    app.dispatch(
        sjis_view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(sjis_snap.byte_len()),
        }]),
    )
    .expect("select");
    let (sjis_src, sjis_bind, _, _) =
        extract_target_text_and_binding(&app, sjis_view, AiInputScope::Selection).expect("extract");
    let bad_prop = AiProposalRecord {
        request_id: 2,
        proposal_id: 2,
        feature: AiFeatureKind::Proofread,
        profile_id: "local-1".to_owned(),
        ai_enable_generation: ai_gen,
        profile_generation: prof_gen,
        save_path_generation: sjis_bind.save_path_gen,
        target_binding: sjis_bind.clone(),
        source_text: AiBudgetedStr::from_str_checked(proc_rt.runtime(), &sjis_src)
            .expect("sjis src"),
        proposed_text: AiBudgetedStr::from_str_checked(proc_rt.runtime(), "絵文字入り😀")
            .expect("sjis prop"),
        completed_normally: true,
        superseded: false,
        diff_view: Some(
            crate::ai_features::compute_ai_proposal_diff_with_lease(
                proc_rt.runtime(),
                &sjis_src,
                "絵文字入り😀",
                None,
            )
            .expect("diff"),
        ),
        applied: false,
        _budget_lease: None,
    };
    let err = apply_proposal_safely(&mut app, sjis_view, &bad_prop, live);
    assert!(matches!(
        err,
        Err(AiApplyRefusalReason::UnencodableInDocumentEncoding { .. })
    ));
    // Encoding and content remain completely untouched.
    assert_eq!(
        app.file_info(sjis_view).expect("info").encoding,
        Encoding::ShiftJis
    );
    let _ = sjis_doc;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn p8_5_3_apply_14_gates_safety_and_stale_refusal() {
    use crate::ai_features::{
        AiApplyRefusalReason, AiFeatureKind, AiInputScope, AiLiveApplySnapshot, AiProposalDiffView,
        AiProposalRecord, apply_proposal_safely, extract_target_text_and_binding,
    };
    use crate::{App, CommandArgs, CommandId, Mode};
    use momiji_core::diff::{DiffCompleteness, DiffLimitReason};
    use momiji_core::{BytePos, Selection};

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);

    let mut app = App::new();
    let doc1 = app.create_document("alpha beta gamma").expect("doc1");
    let view1 = app.add_view(doc1, Mode::Text).expect("view1");
    let doc2 = app.create_document("alpha beta gamma").expect("doc2");
    let view2 = app.add_view(doc2, Mode::Text).expect("view2");

    app.dispatch(
        view1,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(5),
        }]),
    )
    .expect("select");
    let (src, binding, _, _) =
        extract_target_text_and_binding(&app, view1, AiInputScope::Selection).expect("extract");
    let diff = crate::ai_features::compute_ai_proposal_diff_with_lease(
        proc_rt.runtime(),
        &src,
        "ALPHA",
        None,
    )
    .expect("diff");
    let (ai_gen, prof_gen) = {
        let rt = proc_rt.runtime().lock().unwrap();
        (rt.ai_enable_generation(), rt.profile_generation())
    };
    let src_b = AiBudgetedStr::from_str_checked(proc_rt.runtime(), &src).expect("src");
    let prop_b = AiBudgetedStr::from_str_checked(proc_rt.runtime(), "ALPHA").expect("prop");

    let make_prop = || AiProposalRecord {
        request_id: 10,
        proposal_id: 10,
        feature: AiFeatureKind::Rewrite,
        profile_id: "local-1".to_owned(),
        ai_enable_generation: ai_gen,
        profile_generation: prof_gen,
        save_path_generation: binding.save_path_gen,
        target_binding: binding.clone(),
        source_text: src_b.clone(),
        proposed_text: prop_b.clone(),
        completed_normally: true,
        superseded: false,
        diff_view: Some(diff.clone()),
        applied: false,
        _budget_lease: None,
    };
    let base_prop = make_prop();
    let live_ok = AiLiveApplySnapshot {
        ai_enabled: true,
        ai_enable_generation: ai_gen,
        profile_generation: prof_gen,
        has_external_conflict: false,
        ime_composing: false,
    };

    // Gate #1: AI disabled
    let mut live_off = live_ok;
    live_off.ai_enabled = false;
    assert_eq!(
        apply_proposal_safely(&mut app, view1, &base_prop, live_off),
        Err(AiApplyRefusalReason::AiDisabledOrGenerationMismatch)
    );

    // Gate #3a: Incomplete response (truncated / timeout / early EOF)
    let mut p_inc = make_prop();
    p_inc.completed_normally = false;
    assert_eq!(
        apply_proposal_safely(&mut app, view1, &p_inc, live_ok),
        Err(AiApplyRefusalReason::IncompleteResponse)
    );

    // Gate #3b: Incomplete diff (PartialLimitReached)
    let mut p_diff_inc = make_prop();
    p_diff_inc.diff_view = Some(AiBudgeted::new(
        AiProposalDiffView {
            completeness: DiffCompleteness::PartialLimitReached(
                DiffLimitReason::MemoryBudgetExceeded,
            ),
            added_lines: 0,
            removed_lines: 0,
            modified_lines: 0,
            lines: Vec::new(),
        },
        AiBudgetLease::acquire(proc_rt.runtime(), 64).expect("lease"),
    ));
    assert_eq!(
        apply_proposal_safely(&mut app, view1, &p_diff_inc, live_ok),
        Err(AiApplyRefusalReason::IncompleteDiff)
    );

    // Gate #4: Superseded
    let mut p_sup = make_prop();
    p_sup.superseded = true;
    assert_eq!(
        apply_proposal_safely(&mut app, view1, &p_sup, live_ok),
        Err(AiApplyRefusalReason::Superseded)
    );

    // Gate #5: Profile generation mismatch
    let mut live_prof = live_ok;
    live_prof.profile_generation = prof_gen + 1;
    assert_eq!(
        apply_proposal_safely(&mut app, view1, &base_prop, live_prof),
        Err(AiApplyRefusalReason::ProfileGenerationMismatch)
    );

    // Gate #6: Save As path generation mismatch
    let mut p_saveas = make_prop();
    p_saveas.save_path_generation += 1;
    assert_eq!(
        apply_proposal_safely(&mut app, view1, &p_saveas, live_ok),
        Err(AiApplyRefusalReason::SavePathChanged)
    );

    // Gate #7 / #8: Different document / view misapplication blocked
    assert_eq!(
        apply_proposal_safely(&mut app, view2, &base_prop, live_ok),
        Err(AiApplyRefusalReason::ViewMismatch)
    );

    // Gate #12b: IME composing
    let mut live_ime = live_ok;
    live_ime.ime_composing = true;
    assert_eq!(
        apply_proposal_safely(&mut app, view1, &base_prop, live_ime),
        Err(AiApplyRefusalReason::ImeComposing)
    );

    // Gate #12d: External conflict
    let mut live_conf = live_ok;
    live_conf.has_external_conflict = true;
    assert_eq!(
        apply_proposal_safely(&mut app, view1, &base_prop, live_conf),
        Err(AiApplyRefusalReason::ExternalConflictOrUncertain)
    );

    // Gate #12a: Read-only document
    app.set_view_read_only(view1, true).expect("readonly");
    assert_eq!(
        apply_proposal_safely(&mut app, view1, &base_prop, live_ok),
        Err(AiApplyRefusalReason::ReadOnlyDocument)
    );
    app.set_view_read_only(view1, false).expect("writable");

    // Gate #9: Document modified after request creation
    app.dispatch(
        view1,
        CommandId::ReplaceSelection,
        CommandArgs::Text("changed".to_owned()),
    )
    .expect("edit");
    assert_eq!(
        apply_proposal_safely(&mut app, view1, &base_prop, live_ok),
        Err(AiApplyRefusalReason::DocumentChanged)
    );
    let snap2 = app.snapshot(view2).expect("snap2");
    assert_eq!(
        snap2.text(BytePos(0)..BytePos(snap2.byte_len())).unwrap(),
        "alpha beta gamma"
    );
}

#[test]
fn p8_5_3_security_ai_off_unapproved_double_submit_tool_calls_redaction_and_models() {
    use crate::ai_features::{
        AiFeatureKind, AiFeatureOptions, AiUiLanguage, AiWindowController, format_ai_client_error,
    };

    let secret_key = "sk-super-secret-do-not-leak-9999";
    let secret_doc = "CONFIDENTIAL_DOC_BODY_XYZ";
    let tool_calls_resp =
        r#"{"choices":[{"message":{"content":"","tool_calls":[{"id":"1","type":"function"}]},"finish_reason":"tool_calls"}]}"#
            .to_owned();
    let (addr, hits, bodies, stop) = spawn_p8_5_3_echo_mock_server(tool_calls_resp);

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    let profile = AiConnectionProfile::new(
        "sec-local",
        "Sec Local",
        &format!("http://127.0.0.1:{}/v1", addr.port()),
        "sec-model",
        true,
    )
    .expect("profile")
    .with_stream(false);
    let (resolver, _) = CountingDnsResolver::new(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    let provider = OpenAiCompatProvider::new().with_dns_resolver(resolver);
    let cred_store = InMemoryCredentialStore::default();
    cred_store
        .set_secret(
            &profile.id,
            &SecretString::new(secret_key.to_owned()).unwrap(),
        )
        .expect("set secret");

    // 1. AI OFF -> zero network calls for both chat and /v1/models.
    let mut ctrl = AiWindowController::new(1);
    let binding = AiTargetBinding {
        doc_id: 1,
        view_id: 1,
        revision: 1,
        save_path_gen: 0,
        range_start: 0,
        range_end: secret_doc.len(),
        source_sha256: sha256_bytes(secret_doc.as_bytes()),
    };
    assert_eq!(
        ctrl.stage_pending_approval(
            &proc_rt,
            &profile,
            AiFeatureKind::Summarize,
            &AiFeatureOptions::default(),
            secret_doc.to_owned(),
            binding.clone(),
            1,
            1,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            AiEndpointClass::Loopback,
            AiUiLanguage::Japanese,
        ),
        Err(AiRuntimeError::AiDisabled)
    );
    assert_eq!(
        provider.fetch_models_managed(&proc_rt, &profile, &cred_store),
        Err(AiClientError::AiDisabled)
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // 2. Enable AI, stage approval, cancel -> zero HTTP sends.
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
    let _req_cancel = ctrl
        .stage_pending_approval(
            &proc_rt,
            &profile,
            AiFeatureKind::Summarize,
            &AiFeatureOptions::default(),
            secret_doc.to_owned(),
            binding.clone(),
            1,
            1,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            AiEndpointClass::Loopback,
            AiUiLanguage::Japanese,
        )
        .expect("stage");
    ctrl.cancel_current(&proc_rt);
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // 3. Approve once -> double approve rejected; tool_calls response rejected fail-closed;
    //    error message never reflects secret API key or document body.
    let req_id = ctrl
        .stage_pending_approval(
            &proc_rt,
            &profile,
            AiFeatureKind::Summarize,
            &AiFeatureOptions::default(),
            secret_doc.to_owned(),
            binding.clone(),
            1,
            1,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            AiEndpointClass::Loopback,
            AiUiLanguage::Japanese,
        )
        .expect("stage 2");
    let digest = ctrl.pending_approval.as_ref().unwrap().snapshot_digest;
    let cancel_flag = {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.approve_and_enqueue(req_id, digest, Instant::now())
            .expect("first approve");
        assert!(
            rt.approve_and_enqueue(req_id, digest, Instant::now())
                .is_err(),
            "double approval MUST be rejected"
        );
        rt.start_next_queued(Instant::now())
            .expect("start")
            .expect("dequeued")
            .1
    };
    let live = {
        let rt = proc_rt.runtime().lock().unwrap();
        AiLiveVerificationContext {
            ai_enabled: true,
            ai_enable_generation: rt.ai_enable_generation(),
            profile_id: profile.id.clone(),
            profile_generation: rt.profile_generation(),
            credential_generation: rt.credential_generation(),
            model: profile.model.clone(),
            normalized_url: profile.base_url.chat_completions_url(),
            target_binding: binding,
        }
    };
    let err = provider
        .execute_approved_chat_completion(
            &proc_rt,
            req_id,
            &|| live.clone(),
            &cred_store,
            &cancel_flag,
        )
        .expect_err("tool_calls must fail closed");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let ui_err_ja = format_ai_client_error(&err, AiUiLanguage::Japanese);
    let ui_err_en = format_ai_client_error(&err, AiUiLanguage::English);
    assert!(!ui_err_ja.contains(secret_key));
    assert!(!ui_err_ja.contains(secret_doc));
    assert!(!ui_err_en.contains(secret_key));
    assert!(!ui_err_en.contains(secret_doc));

    // Clean up finished slot.
    {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.mark_worker_finishing(req_id, false);
        rt.release_finished(req_id);
    }

    // 4. Models fetch never transmits document body.
    let _ = provider.fetch_models_managed(&proc_rt, &profile, &cred_store);
    let sent = bodies.lock().unwrap();
    if sent.len() >= 2 {
        assert!(sent[1].is_empty(), "/v1/models GET must send empty body");
    }
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn p8_5_3_settings_persistence_multi_window_shared_runtime_and_shutdown() {
    use crate::ai_features::{AiFeatureKind, AiFeatureOptions, AiUiLanguage, AiWindowController};
    use crate::settings::{
        CompatibilityProfile, OperatingSystem, ResolvedSettings, SettingsLayers,
    };

    // 1. AiSettings round-trip through SettingsLayer with zero UnknownKey diagnostics.
    let mut ai_cfg = AiSettings::new_disabled();
    assert!(!ai_cfg.enabled);
    ai_cfg.enabled = true;
    ai_cfg
        .add_profile(
            AiConnectionProfile::new(
                "local-1",
                "Local Ollama",
                "http://127.0.0.1:11434/v1",
                "llama3.2",
                false,
            )
            .expect("profile"),
        )
        .expect("add");
    let mut layer = SettingsLayer::new(SETTINGS_SCHEMA_VERSION, BTreeMap::new()).expect("layer");
    ai_cfg.write_to_settings_layer(&mut layer);

    let resolved = ResolvedSettings::resolve(
        OperatingSystem::MacOs,
        CompatibilityProfile::Momiji,
        SettingsLayers {
            user: Some(&layer),
            ..Default::default()
        },
    );
    assert!(
        resolved.diagnostics.is_empty(),
        "ai.* keys must not produce UnknownKey diagnostics: {:?}",
        resolved.diagnostics
    );
    let restored = AiSettings::from_settings_layer(&layer);
    assert!(restored.enabled);
    assert_eq!(restored.profiles.len(), 1);
    assert_eq!(restored.profiles[0].model, "llama3.2");

    // 2. Two windows sharing one AiProcessRuntime: closing window 1 MUST NOT disable window 2.
    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
    let profile = &restored.profiles[0];

    let mut win1 = AiWindowController::new(1);
    let mut win2 = AiWindowController::new(2);
    let b1 = AiTargetBinding {
        doc_id: 101,
        view_id: 201,
        revision: 1,
        save_path_gen: 0,
        range_start: 0,
        range_end: 5,
        source_sha256: sha256_bytes(b"hello"),
    };
    let b2 = AiTargetBinding {
        doc_id: 102,
        view_id: 202,
        revision: 1,
        save_path_gen: 0,
        range_start: 0,
        range_end: 5,
        source_sha256: sha256_bytes(b"world"),
    };

    win1.stage_pending_approval(
        &proc_rt,
        profile,
        AiFeatureKind::Summarize,
        &AiFeatureOptions::default(),
        "hello".to_owned(),
        b1,
        1,
        1,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        AiUiLanguage::Japanese,
    )
    .expect("win1 stage");

    // Close window 1 -> runtime stays alive and window 2 can still stage and use AI.
    win1.on_window_closed(&proc_rt);
    assert!(!proc_rt.is_shutting_down());
    assert!(proc_rt.runtime().lock().unwrap().ai_enabled());

    win2.stage_pending_approval(
        &proc_rt,
        profile,
        AiFeatureKind::Translate,
        &AiFeatureOptions::default(),
        "world".to_owned(),
        b2,
        1,
        1,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        AiUiLanguage::English,
    )
    .expect("win2 stage after win1 close");

    // Closing window 2 and shutting down process runtime rejects new admissions and returns charge to 0.
    win2.on_window_closed(&proc_rt);
    let rep = proc_rt.shutdown_with_timeout(Duration::from_millis(200));
    assert!(rep.all_finished());
    assert!(proc_rt.is_shutting_down());
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
}

#[test]
fn p8_5_3_nb03_dns_worker_and_shutdown_concurrent_race() {
    // Directly tests NB-03 from Phase 8-5-2 closure: concurrent DNS worker spawn vs shutdown start.
    for _ in 0..16 {
        let proc_rt = AiProcessRuntime::new_isolated_for_test();
        proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
        let barrier = Arc::new(Barrier::new(2));

        let p_dns = Arc::clone(&proc_rt);
        let b_dns = Arc::clone(&barrier);
        let t_dns = std::thread::spawn(move || {
            b_dns.wait();
            p_dns.spawn_tracked_dns_worker(|| {
                std::thread::sleep(Duration::from_millis(2));
            })
        });

        let p_shut = Arc::clone(&proc_rt);
        let b_shut = Arc::clone(&barrier);
        let t_shut = std::thread::spawn(move || {
            b_shut.wait();
            p_shut.shutdown_with_timeout(Duration::from_secs(2))
        });

        let dns_res = t_dns.join().expect("dns thread join");
        let rep = t_shut.join().expect("shutdown thread join");

        // Either rejected with ShuttingDown or tracked and waited to completion.
        match dns_res {
            Ok(()) | Err(AiRuntimeError::ShuttingDown) => {}
            other => panic!("unexpected DNS race outcome: {other:?}"),
        }
        assert_eq!(rep.remaining_dns_workers, 0);
        assert!(rep.all_finished());
        assert_eq!(
            proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
            0
        );
    }
}

// ============================================================================
// Phase 8-5-3-R1 Regression Tests (H-01, H-02, H-03, H-04, M-01, M-02)
// ============================================================================

#[test]
fn p8_5_3_r1_h01_pre_extract_bounds_utf8_large_doc_and_zero_text_copy() {
    use crate::ai_features::{
        AiFeatureError, AiFeatureKind, AiFeatureOptions, AiInputScope, AiUiLanguage,
        extract_target_text_and_binding_checked, reset_text_extract_call_count,
        text_extract_call_count,
    };
    use crate::ai_runtime::AiBudgetLease;
    use crate::{App, CommandArgs, CommandId, Mode};
    use momiji_core::{BytePos, Selection};

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);

    let mut app = App::new();

    // 1. Exact 64 KiB boundary -> allowed (1 extract call), lease drops cleanly to 0.
    let exact_64k = "a".repeat(AI_MAX_INPUT_BYTES);
    let doc_exact = app.create_document(&exact_64k).expect("doc exact");
    let view_exact = app.add_view(doc_exact, Mode::Text).expect("view exact");
    app.dispatch(
        view_exact,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(AI_MAX_INPUT_BYTES),
        }]),
    )
    .expect("select exact");
    let before = text_extract_call_count();
    let ext = extract_target_text_and_binding_checked(
        &app,
        view_exact,
        AiFeatureKind::Summarize,
        &AiFeatureOptions::default(),
        AI_MAX_INPUT_BYTES,
        AiUiLanguage::Japanese,
        proc_rt.runtime(),
    )
    .expect("exact 64 KiB must succeed");
    assert!(text_extract_call_count() > before);
    assert_eq!(ext.text.len(), AI_MAX_INPUT_BYTES);
    assert!(proc_rt.runtime().lock().unwrap().ui_reserved_bytes() >= AI_MAX_INPUT_BYTES);
    drop(ext);
    assert_eq!(proc_rt.runtime().lock().unwrap().ui_reserved_bytes(), 0);

    // 2. 64 KiB + 1 B -> refused BEFORE `Snapshot::text()` (0 extract calls!).
    let over_64k = "a".repeat(AI_MAX_INPUT_BYTES + 1);
    let doc_over = app.create_document(&over_64k).expect("doc over");
    let view_over = app.add_view(doc_over, Mode::Text).expect("view over");
    app.dispatch(
        view_over,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(AI_MAX_INPUT_BYTES + 1),
        }]),
    )
    .expect("select over");
    let c_before_over = text_extract_call_count();
    let err = extract_target_text_and_binding_checked(
        &app,
        view_over,
        AiFeatureKind::Summarize,
        &AiFeatureOptions::default(),
        AI_MAX_INPUT_BYTES,
        AiUiLanguage::Japanese,
        proc_rt.runtime(),
    )
    .expect_err("64 KiB + 1 B must fail");
    assert_eq!(
        err,
        AiFeatureError::InputTooLarge {
            actual: AI_MAX_INPUT_BYTES + 1,
            max: AI_MAX_INPUT_BYTES,
        }
    );
    assert_eq!(
        text_extract_call_count(),
        c_before_over,
        "H-01: Snapshot::text() must NEVER run when input exceeds 64 KiB"
    );
    assert!(!err.message(AiUiLanguage::Japanese).is_empty());
    assert!(!err.message(AiUiLanguage::English).is_empty());

    // 3. Profile-specific smaller limit (4,096 B vs 4,097 B) -> refused with 0 extract calls.
    let doc_prof = app.create_document(&"b".repeat(4097)).expect("doc prof");
    let view_prof = app.add_view(doc_prof, Mode::Text).expect("view prof");
    app.dispatch(
        view_prof,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(4097),
        }]),
    )
    .expect("select prof");
    let c_before_prof = text_extract_call_count();
    let err_prof = extract_target_text_and_binding_checked(
        &app,
        view_prof,
        AiFeatureKind::Proofread,
        &AiFeatureOptions::default(),
        4096,
        AiUiLanguage::English,
        proc_rt.runtime(),
    )
    .expect_err("profile smaller limit must fail");
    assert_eq!(
        err_prof,
        AiFeatureError::InputTooLarge {
            actual: 4097,
            max: 4096,
        }
    );
    assert_eq!(text_extract_call_count(), c_before_prof);

    // 4. Japanese + emoji UTF-8 boundary succeeds.
    let doc_jp = app.create_document("先頭あ😀い末尾").expect("doc jp");
    let view_jp = app.add_view(doc_jp, Mode::Text).expect("view jp");
    let s0 = "先頭".len();
    let s1 = "先頭あ😀い".len();
    app.dispatch(
        view_jp,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(s0),
            head: BytePos(s1),
        }]),
    )
    .expect("select jp");
    let c_before_jp = text_extract_call_count();
    let ext_jp = extract_target_text_and_binding_checked(
        &app,
        view_jp,
        AiFeatureKind::Translate,
        &AiFeatureOptions::default(),
        AI_MAX_INPUT_BYTES,
        AiUiLanguage::Japanese,
        proc_rt.runtime(),
    )
    .expect("valid UTF-8 boundary must succeed");
    assert_eq!(ext_jp.text.as_str(), "あ😀い");
    assert!(text_extract_call_count() > c_before_jp);
    drop(ext_jp);

    // 5. Large document (2 MiB): ExplicitFullDocument AND 1 MiB selection -> 0 extract calls!
    let large_2mib = "x".repeat(2 * 1024 * 1024);
    let doc_big = app.create_document(&large_2mib).expect("doc 2mib");
    let view_big = app.add_view(doc_big, Mode::Text).expect("view 2mib");
    let c_before_full = text_extract_call_count();
    let err_full = extract_target_text_and_binding_checked(
        &app,
        view_big,
        AiFeatureKind::Summarize,
        &AiFeatureOptions {
            scope: AiInputScope::ExplicitFullDocument,
            ..Default::default()
        },
        AI_MAX_INPUT_BYTES,
        AiUiLanguage::Japanese,
        proc_rt.runtime(),
    )
    .expect_err("2 MiB full doc must fail before text extraction");
    assert!(matches!(err_full, AiFeatureError::InputTooLarge { .. }));
    assert_eq!(text_extract_call_count(), c_before_full);

    app.dispatch(
        view_big,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(1024 * 1024),
        }]),
    )
    .expect("select 1mib");
    let c_before_sel = text_extract_call_count();
    let err_sel = extract_target_text_and_binding_checked(
        &app,
        view_big,
        AiFeatureKind::Summarize,
        &AiFeatureOptions::default(),
        AI_MAX_INPUT_BYTES,
        AiUiLanguage::Japanese,
        proc_rt.runtime(),
    )
    .expect_err("1 MiB selection must fail before text extraction");
    assert!(matches!(err_sel, AiFeatureError::InputTooLarge { .. }));
    assert_eq!(text_extract_call_count(), c_before_sel);

    // 6. Custom instruction 4 KiB OK vs 4 KiB + 1 B rejected with 0 extract calls.
    let instr_ok = AiFeatureOptions {
        custom_instruction: "k".repeat(AI_MAX_INSTRUCTION_BYTES),
        ..Default::default()
    };
    let ext_instr = extract_target_text_and_binding_checked(
        &app,
        view_jp,
        AiFeatureKind::CustomInstruction,
        &instr_ok,
        AI_MAX_INPUT_BYTES,
        AiUiLanguage::Japanese,
        proc_rt.runtime(),
    )
    .expect("4 KiB instruction must succeed");
    drop(ext_instr);

    let instr_over = AiFeatureOptions {
        custom_instruction: "k".repeat(AI_MAX_INSTRUCTION_BYTES + 1),
        ..Default::default()
    };
    let c_before_instr = text_extract_call_count();
    let err_instr = extract_target_text_and_binding_checked(
        &app,
        view_jp,
        AiFeatureKind::CustomInstruction,
        &instr_over,
        AI_MAX_INPUT_BYTES,
        AiUiLanguage::Japanese,
        proc_rt.runtime(),
    )
    .expect_err("4 KiB + 1 B instruction must fail");
    assert_eq!(
        err_instr,
        AiFeatureError::InstructionTooLarge {
            actual: AI_MAX_INSTRUCTION_BYTES + 1,
            max: AI_MAX_INSTRUCTION_BYTES,
        }
    );
    assert_eq!(text_extract_call_count(), c_before_instr);

    // 7. Budget exhaustion before text extraction -> BudgetExceeded with 0 extract calls!
    let avail = proc_rt.runtime().lock().unwrap().available_budget_bytes();
    let _fill = AiBudgetLease::acquire(proc_rt.runtime(), avail - 64).expect("fill budget");
    let c_before_budget = text_extract_call_count();
    let err_budget = extract_target_text_and_binding_checked(
        &app,
        view_jp,
        AiFeatureKind::Summarize,
        &AiFeatureOptions::default(),
        AI_MAX_INPUT_BYTES,
        AiUiLanguage::Japanese,
        proc_rt.runtime(),
    )
    .expect_err("budget exhaustion must fail before text extraction");
    assert!(matches!(err_budget, AiFeatureError::BudgetExceeded { .. }));
    assert_eq!(text_extract_call_count(), c_before_budget);
    let _ = reset_text_extract_call_count;
    drop(_fill);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
}

#[test]
fn p8_5_3_r1_h02_ui_owned_budget_accounting_coexistence_channel_and_zero_leak() {
    use crate::ai_features::{
        AiApplyRefusalReason, AiFeatureKind, AiFeatureOptions, AiLiveApplySnapshot,
        AiProposalRecord, AiUiLanguage, AiWindowController, apply_proposal_safely_with_budget,
        extract_target_text_and_binding_checked,
    };
    use crate::ai_runtime::AiBudgetLease;
    use crate::{App, CommandArgs, CommandId, Mode};
    use momiji_core::{BytePos, Selection};

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);

    // 1. Exact 8 MiB allowed, 8 MiB + 1 B rejected with 0 alloc.
    let max_dynamic = AI_RUNTIME_MAX_BUDGET_BYTES - AI_CONTAINER_BASE_BYTES;
    let lease_exact =
        AiBudgetLease::acquire(proc_rt.runtime(), max_dynamic).expect("exact 8 MiB allowed");
    assert_eq!(
        proc_rt.runtime().lock().unwrap().reserved_bytes(),
        AI_RUNTIME_MAX_BUDGET_BYTES
    );
    assert!(matches!(
        AiBudgetLease::acquire(proc_rt.runtime(), 1),
        Err(AiRuntimeError::BudgetExceeded { .. })
    ));
    drop(lease_exact);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );

    // 2. Channel transit delay keeps lease alive; dropping receiver/sender or unwinding panic releases it.
    let (tx, rx) = std::sync::mpsc::channel::<(Arc<str>, AiBudgetLease)>();
    let lease_ch = AiBudgetLease::acquire(proc_rt.runtime(), 4096).expect("ch lease");
    tx.send((Arc::from("queued-result"), lease_ch))
        .expect("send");
    assert_eq!(proc_rt.runtime().lock().unwrap().ui_reserved_bytes(), 4096);
    drop(rx); // Unconsumed channel drop must release lease cleanly.
    assert_eq!(proc_rt.runtime().lock().unwrap().ui_reserved_bytes(), 0);

    let rt_panic = Arc::clone(proc_rt.runtime());
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _lease_p = AiBudgetLease::acquire(&rt_panic, 8192).expect("panic lease");
        panic!("simulated worker panic");
    }));
    assert_eq!(proc_rt.runtime().lock().unwrap().ui_reserved_bytes(), 0);

    // 3. Multi-window coexistence + 100x render Arc::clone causes 0 byte growth + apply budget check.
    let profile = AiConnectionProfile::new(
        "h02-local",
        "H02 Local",
        "http://127.0.0.1:11434/v1",
        "llama3.2",
        false,
    )
    .expect("profile");
    let mut app = App::new();
    let doc = app.create_document("Hello world!").expect("doc");
    let view = app.add_view(doc, Mode::Text).expect("view");
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(12),
        }]),
    )
    .expect("select");

    let ext = extract_target_text_and_binding_checked(
        &app,
        view,
        AiFeatureKind::Proofread,
        &AiFeatureOptions::default(),
        AI_MAX_INPUT_BYTES,
        AiUiLanguage::Japanese,
        proc_rt.runtime(),
    )
    .expect("extract");
    let mut win1 = AiWindowController::new(1);
    let mut win2 = AiWindowController::new(2);

    win1.stage_pending_approval(
        &proc_rt,
        &profile,
        AiFeatureKind::Proofread,
        &AiFeatureOptions::default(),
        ext.text.to_string(),
        ext.binding.clone(),
        1,
        1,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        AiUiLanguage::Japanese,
    )
    .expect("win1 stage");
    win2.stage_pending_approval(
        &proc_rt,
        &profile,
        AiFeatureKind::Summarize,
        &AiFeatureOptions::default(),
        ext.text.to_string(),
        ext.binding.clone(),
        1,
        1,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        AiUiLanguage::English,
    )
    .expect("win2 stage");
    drop(ext);

    let reserved_before_render = proc_rt.runtime().lock().unwrap().reserved_bytes();
    for _ in 0..100 {
        let _r1 = win1.pending_approval.as_ref().map(Arc::clone);
        let _r2 = win2.pending_approval.as_ref().map(Arc::clone);
    }
    assert_eq!(
        proc_rt.runtime().lock().unwrap().reserved_bytes(),
        reserved_before_render,
        "repeated render Arc::clone must not grow owned budget"
    );

    // Apply with exhausted budget -> refused with BudgetExceeded.
    let diff = crate::ai_features::compute_ai_proposal_diff_with_lease(
        proc_rt.runtime(),
        "Hello world!",
        "Hello, world!",
        None,
    )
    .expect("diff");
    let (ai_gen, prof_gen) = {
        let rt = proc_rt.runtime().lock().unwrap();
        (rt.ai_enable_generation(), rt.profile_generation())
    };
    let prop_lease =
        AiBudgetLease::acquire(proc_rt.runtime(), AiProposalRecord::metadata_budget_bytes())
            .expect("prop lease");
    let prop = AiProposalRecord {
        request_id: 99,
        proposal_id: 99,
        feature: AiFeatureKind::Proofread,
        profile_id: profile.id.clone(),
        ai_enable_generation: ai_gen,
        profile_generation: prof_gen,
        save_path_generation: 0,
        target_binding: win1
            .pending_approval
            .as_ref()
            .unwrap()
            .target_binding
            .clone(),
        source_text: AiBudgetedStr::from_str_checked(proc_rt.runtime(), "Hello world!")
            .expect("src"),
        proposed_text: AiBudgetedStr::from_str_checked(proc_rt.runtime(), "Hello, world!")
            .expect("prop"),
        completed_normally: true,
        superseded: false,
        diff_view: Some(diff),
        applied: false,
        _budget_lease: Some(prop_lease),
    };
    let live = AiLiveApplySnapshot {
        ai_enabled: true,
        ai_enable_generation: ai_gen,
        profile_generation: prof_gen,
        has_external_conflict: false,
        ime_composing: false,
    };
    let rem = proc_rt.runtime().lock().unwrap().available_budget_bytes();
    let _blocker = AiBudgetLease::acquire(proc_rt.runtime(), rem).expect("fill remaining");
    assert_eq!(
        apply_proposal_safely_with_budget(&mut app, view, &prop, live, proc_rt.runtime()),
        Err(AiApplyRefusalReason::BudgetExceeded)
    );
    drop(_blocker);
    apply_proposal_safely_with_budget(&mut app, view, &prop, live, proc_rt.runtime())
        .expect("apply with available budget must succeed");

    // Closing both windows & dropping proposal returns dynamic & UI budget to exact 0 B.
    drop(prop);
    win1.on_window_closed(&proc_rt);
    win2.on_window_closed(&proc_rt);
    assert_eq!(proc_rt.runtime().lock().unwrap().ui_reserved_bytes(), 0);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
}

#[test]
fn p8_5_3_r1_h03_aux_workers_bounded_tracking_race_and_shutdown() {
    use crate::ai_runtime::{AI_AUX_WORKER_RESERVE_BYTES, AI_MAX_AUX_WORKERS};

    // 1. Cap enforcement: fill all 4 aux slots via Barrier -> 5th rejected with AuxWorkerBusy,
    //    AND spawning an inner DNS worker while aux slots are full NEVER deadlocks.
    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);

    let start_barrier = Arc::new(Barrier::new(AI_MAX_AUX_WORKERS + 1));
    let release_barrier = Arc::new(Barrier::new(AI_MAX_AUX_WORKERS + 1));

    for i in 0..AI_MAX_AUX_WORKERS {
        let sb = Arc::clone(&start_barrier);
        let rb = Arc::clone(&release_barrier);
        proc_rt
            .spawn_tracked_aux_worker(&format!("test-aux-{i}"), move || {
                sb.wait();
                rb.wait();
            })
            .expect("within aux cap");
    }
    start_barrier.wait();
    assert_eq!(proc_rt.tracked_aux_worker_count(), AI_MAX_AUX_WORKERS);
    assert_eq!(
        proc_rt
            .runtime()
            .lock()
            .unwrap()
            .aux_workers_reserved_bytes(),
        AI_MAX_AUX_WORKERS * AI_AUX_WORKER_RESERVE_BYTES
    );

    // 5th aux worker must be rejected before spawning.
    assert_eq!(
        proc_rt.spawn_tracked_aux_worker("test-aux-overflow", || {}),
        Err(AiRuntimeError::AuxWorkerBusy {
            max: AI_MAX_AUX_WORKERS
        })
    );

    // Inner DNS worker can still run concurrently (separate slot pool -> zero deadlock).
    let dns_done = Arc::new(AtomicBool::new(false));
    let dns_done_c = Arc::clone(&dns_done);
    proc_rt
        .spawn_tracked_dns_worker(move || {
            dns_done_c.store(true, Ordering::SeqCst);
        })
        .expect("inner DNS worker must not deadlock against full aux pool");

    release_barrier.wait();
    let rep = proc_rt.shutdown_with_timeout(Duration::from_secs(2));
    assert!(dns_done.load(Ordering::SeqCst));
    assert!(rep.all_finished());
    assert_eq!(rep.remaining_aux_workers, 0);
    assert_eq!(
        proc_rt
            .runtime()
            .lock()
            .unwrap()
            .aux_workers_reserved_bytes(),
        0
    );
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );

    // 2. Concurrent aux worker spawn vs shutdown_with_timeout race (16 iterations, Barrier-synced).
    for _ in 0..16 {
        let p = AiProcessRuntime::new_isolated_for_test();
        p.runtime().lock().unwrap().set_ai_enabled(true);
        let b = Arc::new(Barrier::new(2));

        let p_aux = Arc::clone(&p);
        let b_aux = Arc::clone(&b);
        let t_aux = std::thread::spawn(move || {
            b_aux.wait();
            p_aux.spawn_tracked_aux_worker("race-aux", || {
                std::thread::sleep(Duration::from_millis(2));
            })
        });

        let p_shut = Arc::clone(&p);
        let b_shut = Arc::clone(&b);
        let t_shut = std::thread::spawn(move || {
            b_shut.wait();
            p_shut.shutdown_with_timeout(Duration::from_secs(2))
        });

        let aux_res = t_aux.join().expect("aux join");
        let rep = t_shut.join().expect("shut join");
        match aux_res {
            Ok(()) | Err(AiRuntimeError::ShuttingDown) => {}
            other => panic!("unexpected aux race outcome: {other:?}"),
        }
        assert_eq!(rep.remaining_aux_workers, 0);
        assert!(rep.all_finished());
        assert_eq!(p.runtime().lock().unwrap().dynamic_reserved_bytes(), 0);
    }
}

#[test]
fn p8_5_3_r1_h04_live_target_reverification_invalidation_and_zero_http_send() {
    use crate::ai_features::{
        AiFeatureKind, AiFeatureOptions, AiInputScope, AiLiveTargetTracker, AiUiLanguage,
        AiWindowController, extract_target_text_and_binding_checked,
        reconstruct_live_verification_context,
    };
    use crate::{App, CommandArgs, CommandId, Mode};
    use momiji_core::{BytePos, Selection};

    let resp_json =
        r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#.to_owned();
    let (addr, hits, bodies, stop) = spawn_p8_5_3_echo_mock_server(resp_json);

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);

    let mut ai_settings = AiSettings::new_disabled();
    ai_settings.enabled = true;
    let profile = AiConnectionProfile::new(
        "h04-local",
        "H04 Local",
        &format!("http://127.0.0.1:{}/v1", addr.port()),
        "h04-model",
        false,
    )
    .expect("profile")
    .with_stream(false);
    ai_settings.add_profile(profile.clone()).expect("add");
    ai_settings.active_profile_id = Some(profile.id.clone());

    let mut app = App::new();
    let doc1 = app.create_document("ABCDEFGH").expect("doc1");
    let view1 = app.add_view(doc1, Mode::Text).expect("view1");
    let doc2 = app.create_document("ABCDEFGH").expect("doc2");
    let view2 = app.add_view(doc2, Mode::Text).expect("view2");

    app.dispatch(
        view1,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(4),
        }]),
    )
    .expect("select ABCD");

    let opts = AiFeatureOptions {
        custom_instruction: "要約して".to_owned(),
        ..Default::default()
    };
    let ext = extract_target_text_and_binding_checked(
        &app,
        view1,
        AiFeatureKind::CustomInstruction,
        &opts,
        profile.max_input_bytes,
        AiUiLanguage::Japanese,
        proc_rt.runtime(),
    )
    .expect("extract");
    let mut ctrl = AiWindowController::new(1);
    let _req1 = ctrl
        .stage_pending_approval(
            &proc_rt,
            &profile,
            AiFeatureKind::CustomInstruction,
            &opts,
            ext.text.to_string(),
            ext.binding.clone(),
            1,
            1,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            AiEndpointClass::Loopback,
            AiUiLanguage::Japanese,
        )
        .expect("stage");
    let approval = Arc::clone(ctrl.pending_approval.as_ref().unwrap());
    drop(ext);

    // 1. Selection moved WITHOUT editing document -> target_binding mismatch detected!
    app.dispatch(
        view1,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(4),
            head: BytePos(8),
        }]),
    )
    .expect("move selection to EFGH");
    let moved_ctx = reconstruct_live_verification_context(
        &app,
        view1,
        AiInputScope::Selection,
        approval.instruction_sha256,
        &opts.custom_instruction,
        &ai_settings,
        proc_rt.runtime(),
    )
    .expect("live reconstructed");
    assert_ne!(
        moved_ctx.target_binding, approval.target_binding,
        "H-04: moving selection without editing doc must produce a different target_binding"
    );

    // 2. Selection cleared -> range 0..0 mismatches approved 0..4.
    app.dispatch(
        view1,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection::caret(BytePos(0))]),
    )
    .expect("clear selection");
    let cleared_ctx = reconstruct_live_verification_context(
        &app,
        view1,
        AiInputScope::Selection,
        approval.instruction_sha256,
        &opts.custom_instruction,
        &ai_settings,
        proc_rt.runtime(),
    )
    .expect("reconstruct cleared");
    assert_ne!(cleared_ctx.target_binding, approval.target_binding);

    // 3. Switched to different document/view -> mismatch detected.
    app.dispatch(
        view2,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(4),
        }]),
    )
    .expect("select view2");
    let other_ctx = reconstruct_live_verification_context(
        &app,
        view2,
        AiInputScope::Selection,
        approval.instruction_sha256,
        &opts.custom_instruction,
        &ai_settings,
        proc_rt.runtime(),
    )
    .expect("reconstruct view2");
    assert_ne!(other_ctx.target_binding, approval.target_binding);

    // 4. Instruction changed -> Err(TargetBindingMismatch) fail-closed.
    app.dispatch(
        view1,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(4),
        }]),
    )
    .expect("restore selection");
    assert_eq!(
        reconstruct_live_verification_context(
            &app,
            view1,
            AiInputScope::Selection,
            approval.instruction_sha256,
            "別の指示へ変更",
            &ai_settings,
            proc_rt.runtime(),
        ),
        Err(AiInvalidationReason::TargetBindingMismatch)
    );

    // 5. AI OFF -> Err(AiDisabled) fail-closed.
    ai_settings.enabled = false;
    assert_eq!(
        reconstruct_live_verification_context(
            &app,
            view1,
            AiInputScope::Selection,
            approval.instruction_sha256,
            &opts.custom_instruction,
            &ai_settings,
            proc_rt.runtime(),
        ),
        Err(AiInvalidationReason::AiDisabled)
    );
    ai_settings.enabled = true;

    // 6. Post-approval, pre-send invalidation at BeforeFinalReverify gate -> 0 HTTP sends!
    let live_ok = reconstruct_live_verification_context(
        &app,
        view1,
        AiInputScope::Selection,
        approval.instruction_sha256,
        &opts.custom_instruction,
        &ai_settings,
        proc_rt.runtime(),
    )
    .expect("live ok");
    assert_eq!(live_ok.target_binding, approval.target_binding);

    let tracker = AiLiveTargetTracker::new_valid(live_ok.clone());
    let tracker_gate = tracker.clone();
    let gates = PreSendTestGates::new(Arc::new(move |pt| {
        if pt == PreSendGatePoint::BeforeFinalReverify {
            tracker_gate.invalidate();
        }
    }));
    let (resolver, _) = CountingDnsResolver::new(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    let provider_gated = OpenAiCompatProvider::new()
        .with_dns_resolver(Arc::clone(&resolver) as Arc<dyn DnsResolver>)
        .with_test_gates(gates);
    let cred_store = InMemoryCredentialStore::default();

    let cancel_flag = {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.approve_and_enqueue(
            approval.request_id,
            approval.snapshot_digest,
            Instant::now(),
        )
        .expect("approve");
        rt.start_next_queued(Instant::now())
            .expect("start")
            .expect("dequeued")
            .1
    };
    let send_err = provider_gated
        .execute_approved_chat_completion(
            &proc_rt,
            approval.request_id,
            &|| tracker.snapshot_for_worker(proc_rt.runtime()),
            &cred_store,
            &cancel_flag,
        )
        .expect_err("post-approval pre-send invalidation MUST abort before HTTP send");
    assert!(matches!(send_err, AiClientError::Invalidated(_)));
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "H-04: invalidated request MUST send 0 HTTP requests"
    );
    {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.mark_worker_finishing(approval.request_id, false);
        rt.release_finished(approval.request_id);
    }
    drop(approval);
    ctrl.cancel_current(&proc_rt);

    // 7. Normal valid send -> exactly 1 HTTP request and exact SHA-256 match.
    let ext2 = extract_target_text_and_binding_checked(
        &app,
        view1,
        AiFeatureKind::CustomInstruction,
        &opts,
        profile.max_input_bytes,
        AiUiLanguage::Japanese,
        proc_rt.runtime(),
    )
    .expect("extract 2");
    let req2 = ctrl
        .stage_pending_approval(
            &proc_rt,
            &profile,
            AiFeatureKind::CustomInstruction,
            &opts,
            ext2.text.to_string(),
            ext2.binding.clone(),
            1,
            1,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            AiEndpointClass::Loopback,
            AiUiLanguage::Japanese,
        )
        .expect("stage 2");
    let app2 = Arc::clone(ctrl.pending_approval.as_ref().unwrap());
    drop(ext2);
    let tracker2 = AiLiveTargetTracker::new_valid(live_ok);
    let flag2 = {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.approve_and_enqueue(req2, app2.snapshot_digest, Instant::now())
            .expect("approve 2");
        rt.start_next_queued(Instant::now())
            .expect("start 2")
            .expect("dequeued 2")
            .1
    };
    let provider_ok = OpenAiCompatProvider::new().with_dns_resolver(resolver);
    let parsed = provider_ok
        .execute_approved_chat_completion(
            &proc_rt,
            req2,
            &|| tracker2.snapshot_for_worker(proc_rt.runtime()),
            &cred_store,
            &flag2,
        )
        .expect("valid send ok");
    assert_eq!(parsed.content, "ok");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let sent_hex = crate::ai_features::hex_encode_32(&sha256_bytes(&bodies.lock().unwrap()[0]));
    assert_eq!(sent_hex, app2.exact_body_sha256_hex);

    {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.mark_worker_finishing(req2, true);
        rt.release_finished(req2);
    }
    drop(app2);
    ctrl.on_window_closed(&proc_rt);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn p8_5_3_r1_m01_full_payload_preview_consistency_and_secret_redaction() {
    use crate::ai_features::{
        AI_APPROVAL_PREVIEW_MAX_BYTES, AiFeatureKind, AiFeatureOptions, AiUiLanguage,
        AiWindowController,
    };

    let secret_key = "sk-m01-never-show-in-preview-7777";
    let tail_marker = "TAIL_MARKER_日本語_END_98765";
    let long_body = format!(
        "{}{}",
        "長文テスト本文。".repeat(300), // > 4 KiB
        tail_marker
    );
    assert!(long_body.len() > AI_APPROVAL_PREVIEW_MAX_BYTES);

    let resp_json =
        r#"{"choices":[{"message":{"content":"done"},"finish_reason":"stop"}]}"#.to_owned();
    let (addr, hits, bodies, stop) = spawn_p8_5_3_echo_mock_server(resp_json);

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
    let profile = AiConnectionProfile::new(
        "m01-local",
        "M01 Local",
        &format!("http://127.0.0.1:{}/v1", addr.port()),
        "m01-model",
        true,
    )
    .expect("profile")
    .with_stream(false);
    let cred_store = InMemoryCredentialStore::default();
    cred_store
        .set_secret(
            &profile.id,
            &SecretString::new(secret_key.to_owned()).unwrap(),
        )
        .expect("set secret");

    let opts = AiFeatureOptions {
        custom_instruction: "重要点を箇条書きにしてください".to_owned(),
        ..Default::default()
    };
    let binding = AiTargetBinding {
        doc_id: 1,
        view_id: 1,
        revision: 1,
        save_path_gen: 0,
        range_start: 0,
        range_end: long_body.len(),
        source_sha256: sha256_bytes(long_body.as_bytes()),
    };

    let mut ctrl = AiWindowController::new(1);
    let req_id = ctrl
        .stage_pending_approval(
            &proc_rt,
            &profile,
            AiFeatureKind::CustomInstruction,
            &opts,
            long_body.clone(),
            binding.clone(),
            1,
            20,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            AiEndpointClass::Loopback,
            AiUiLanguage::Japanese,
        )
        .expect("stage");

    let approval = Arc::clone(ctrl.pending_approval.as_ref().unwrap());
    assert!(
        approval.preview_truncated,
        "M-01: long text must flag truncation"
    );
    assert!(approval.has_auth);
    assert!(
        approval.sent_messages.iter().any(|m| m.role == "system"),
        "M-01: full payload must expose system prompt"
    );
    let combined_sent: String = approval
        .sent_messages
        .iter()
        .map(|m| m.content.as_ref())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(combined_sent.contains(&opts.custom_instruction));
    assert!(
        combined_sent.contains(tail_marker),
        "M-01: full payload inspection must contain non-truncated tail"
    );
    assert!(!combined_sent.contains(secret_key));
    assert!(!approval.preview_text.contains(secret_key));

    // Verify exact match with runtime snapshot & actual HTTP wire body.
    {
        let rt = proc_rt.runtime().lock().unwrap();
        let snap = rt.pending_snapshot(req_id).expect("snap");
        assert_eq!(approval.sent_messages.len(), snap.messages().len());
        for (disp, canonical) in approval.sent_messages.iter().zip(snap.messages().iter()) {
            assert_eq!(disp.role, canonical.role);
            assert_eq!(disp.content.as_str(), canonical.content.as_str());
        }
    }
    let cancel_flag = {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.approve_and_enqueue(req_id, approval.snapshot_digest, Instant::now())
            .expect("approve");
        rt.start_next_queued(Instant::now())
            .expect("start")
            .expect("dequeued")
            .1
    };
    let live = {
        let rt = proc_rt.runtime().lock().unwrap();
        AiLiveVerificationContext {
            ai_enabled: true,
            ai_enable_generation: rt.ai_enable_generation(),
            profile_id: profile.id.clone(),
            profile_generation: rt.profile_generation(),
            credential_generation: rt.credential_generation(),
            model: profile.model.clone(),
            normalized_url: profile.base_url.chat_completions_url(),
            target_binding: binding,
        }
    };
    let (resolver, _) = CountingDnsResolver::new(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    let provider = OpenAiCompatProvider::new().with_dns_resolver(resolver);
    provider
        .execute_approved_chat_completion(
            &proc_rt,
            req_id,
            &|| live.clone(),
            &cred_store,
            &cancel_flag,
        )
        .expect("send ok");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let wire_guard = bodies.lock().unwrap();
    let wire_str = String::from_utf8_lossy(&wire_guard[0]);
    assert!(wire_str.contains(tail_marker));
    assert!(!wire_str.contains(secret_key));
    drop(wire_guard);

    {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.mark_worker_finishing(req_id, true);
        rt.release_finished(req_id);
    }
    drop(approval);
    ctrl.on_window_closed(&proc_rt);
    assert_eq!(proc_rt.runtime().lock().unwrap().ui_reserved_bytes(), 0);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
    stop.store(true, Ordering::SeqCst);
}

#[test]
fn p8_5_3_r1_m02_settings_form_validation_persistence_compat_and_invalidation() {
    use crate::ai_features::{
        AI_MIN_CONFIGURABLE_IO_BYTES, AiFeatureKind, AiFeatureOptions, AiProfileFormInput,
        AiUiLanguage, AiWindowController, validate_ai_profile_form,
    };

    let valid_form = AiProfileFormInput {
        name: "Local Ollama".to_owned(),
        base_url: "http://127.0.0.1:11434/v1".to_owned(),
        model: "llama3.2".to_owned(),
        connect_timeout_secs: "10".to_owned(),
        first_byte_timeout_secs: "30".to_owned(),
        idle_chunk_timeout_secs: "15".to_owned(),
        total_timeout_secs: "120".to_owned(),
        max_input_bytes: "65536".to_owned(),
        max_output_bytes: "131072".to_owned(),
        use_auth: false,
        stream: true,
    };
    let ok_prof =
        validate_ai_profile_form("local-1", &valid_form, AiUiLanguage::Japanese).expect("valid");
    assert_eq!(ok_prof.timeouts.connect_timeout().as_secs(), 10);
    assert_eq!(ok_prof.timeouts.first_byte_timeout().as_secs(), 30);
    assert_eq!(ok_prof.timeouts.idle_chunk_timeout().as_secs(), 15);
    assert_eq!(ok_prof.timeouts.total_timeout().as_secs(), 120);
    assert_eq!(ok_prof.max_input_bytes, AI_MAX_INPUT_BYTES);
    assert_eq!(ok_prof.max_output_bytes, AI_MAX_OUTPUT_BYTES);

    // Exact min/max boundary acceptance
    let min_form = AiProfileFormInput {
        connect_timeout_secs: AI_CONNECT_TIMEOUT_MIN_SECS.to_string(),
        first_byte_timeout_secs: AI_FIRST_BYTE_TIMEOUT_MIN_SECS.to_string(),
        idle_chunk_timeout_secs: AI_IDLE_CHUNK_TIMEOUT_MIN_SECS.to_string(),
        total_timeout_secs: AI_TOTAL_TIMEOUT_MIN_SECS.to_string(),
        max_input_bytes: AI_MIN_CONFIGURABLE_IO_BYTES.to_string(),
        max_output_bytes: AI_MIN_CONFIGURABLE_IO_BYTES.to_string(),
        ..valid_form.clone()
    };
    assert!(validate_ai_profile_form("local-1", &min_form, AiUiLanguage::English).is_ok());

    let max_form = AiProfileFormInput {
        connect_timeout_secs: AI_CONNECT_TIMEOUT_MAX_SECS.to_string(),
        first_byte_timeout_secs: AI_FIRST_BYTE_TIMEOUT_MAX_SECS.to_string(),
        idle_chunk_timeout_secs: AI_IDLE_CHUNK_TIMEOUT_MAX_SECS.to_string(),
        total_timeout_secs: AI_TOTAL_TIMEOUT_MAX_SECS.to_string(),
        max_input_bytes: AI_MAX_INPUT_BYTES.to_string(),
        max_output_bytes: AI_MAX_OUTPUT_BYTES.to_string(),
        ..valid_form.clone()
    };
    assert!(validate_ai_profile_form("local-1", &max_form, AiUiLanguage::English).is_ok());

    // Out-of-range, zero, non-numeric ("unlimited"), and over-cap values MUST all be rejected.
    let bad_cases: Vec<AiProfileFormInput> = vec![
        AiProfileFormInput {
            connect_timeout_secs: "2".into(),
            ..valid_form.clone()
        },
        AiProfileFormInput {
            connect_timeout_secs: "31".into(),
            ..valid_form.clone()
        },
        AiProfileFormInput {
            connect_timeout_secs: "unlimited".into(),
            ..valid_form.clone()
        },
        AiProfileFormInput {
            first_byte_timeout_secs: "4".into(),
            ..valid_form.clone()
        },
        AiProfileFormInput {
            first_byte_timeout_secs: "181".into(),
            ..valid_form.clone()
        },
        AiProfileFormInput {
            idle_chunk_timeout_secs: "4".into(),
            ..valid_form.clone()
        },
        AiProfileFormInput {
            idle_chunk_timeout_secs: "61".into(),
            ..valid_form.clone()
        },
        AiProfileFormInput {
            total_timeout_secs: "14".into(),
            ..valid_form.clone()
        },
        AiProfileFormInput {
            total_timeout_secs: "601".into(),
            ..valid_form.clone()
        },
        AiProfileFormInput {
            max_input_bytes: "1023".into(),
            ..valid_form.clone()
        },
        AiProfileFormInput {
            max_input_bytes: "65537".into(),
            ..valid_form.clone()
        },
        AiProfileFormInput {
            max_output_bytes: "1023".into(),
            ..valid_form.clone()
        },
        AiProfileFormInput {
            max_output_bytes: "131073".into(),
            ..valid_form.clone()
        },
        AiProfileFormInput {
            base_url: "http://user:pass@127.0.0.1:11434/v1".into(),
            ..valid_form.clone()
        },
        AiProfileFormInput {
            base_url: "ftp://127.0.0.1:11434/v1".into(),
            ..valid_form.clone()
        },
    ];
    for bad in &bad_cases {
        let ja_err = validate_ai_profile_form("local-1", bad, AiUiLanguage::Japanese)
            .expect_err("invalid form must be rejected (JA)");
        let en_err = validate_ai_profile_form("local-1", bad, AiUiLanguage::English)
            .expect_err("invalid form must be rejected (EN)");
        assert!(!ja_err.is_empty() && !en_err.is_empty());
    }

    // Persistence round-trip + backward compatibility with older settings files lacking timeout/IO keys.
    let mut cfg = AiSettings::new_disabled();
    cfg.enabled = true;
    let custom_prof = validate_ai_profile_form(
        "local-1",
        &AiProfileFormInput {
            connect_timeout_secs: "12".into(),
            first_byte_timeout_secs: "45".into(),
            idle_chunk_timeout_secs: "20".into(),
            total_timeout_secs: "180".into(),
            max_input_bytes: "32768".into(),
            max_output_bytes: "65536".into(),
            ..valid_form
        },
        AiUiLanguage::Japanese,
    )
    .expect("custom valid");
    cfg.add_profile(custom_prof.clone()).expect("add");
    cfg.active_profile_id = Some("local-1".into());

    let mut layer = SettingsLayer::new(SETTINGS_SCHEMA_VERSION, BTreeMap::new()).expect("layer");
    cfg.write_to_settings_layer(&mut layer);
    let restored = AiSettings::from_settings_layer(&layer);
    assert_eq!(restored.profiles.len(), 1);
    assert_eq!(
        restored.profiles[0].timeouts.connect_timeout().as_secs(),
        12
    );
    assert_eq!(
        restored.profiles[0].timeouts.first_byte_timeout().as_secs(),
        45
    );
    assert_eq!(
        restored.profiles[0].timeouts.idle_chunk_timeout().as_secs(),
        20
    );
    assert_eq!(restored.profiles[0].timeouts.total_timeout().as_secs(), 180);
    assert_eq!(restored.profiles[0].max_input_bytes, 32768);
    assert_eq!(restored.profiles[0].max_output_bytes, 65536);

    // Older settings file without timeout/IO keys falls back cleanly to safe defaults.
    let mut legacy_entries = BTreeMap::new();
    legacy_entries.insert("ai.enabled".into(), "true".into());
    legacy_entries.insert("ai.active_profile_id".into(), "legacy-1".into());
    legacy_entries.insert("ai.profile_count".into(), "1".into());
    legacy_entries.insert("ai.profile_0.id".into(), "legacy-1".into());
    legacy_entries.insert("ai.profile_0.name".into(), "Legacy".into());
    legacy_entries.insert(
        "ai.profile_0.base_url".into(),
        "http://127.0.0.1:11434/v1".into(),
    );
    legacy_entries.insert("ai.profile_0.model".into(), "llama3.2".into());
    let legacy_layer = SettingsLayer::new(SETTINGS_SCHEMA_VERSION, legacy_entries).expect("legacy");
    let legacy_restored = AiSettings::from_settings_layer(&legacy_layer);
    assert_eq!(legacy_restored.profiles.len(), 1);
    assert_eq!(legacy_restored.profiles[0].timeouts, AiTimeouts::default());
    assert_eq!(
        legacy_restored.profiles[0].max_input_bytes,
        AI_MAX_INPUT_BYTES
    );
    assert_eq!(
        legacy_restored.profiles[0].max_output_bytes,
        AI_MAX_OUTPUT_BYTES
    );

    // Changing profile invalidates staged pending approvals without touching DNS/HTTP.
    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
    let mut ctrl = AiWindowController::new(1);
    let binding = AiTargetBinding {
        doc_id: 1,
        view_id: 1,
        revision: 1,
        save_path_gen: 0,
        range_start: 0,
        range_end: 5,
        source_sha256: sha256_bytes(b"hello"),
    };
    ctrl.stage_pending_approval(
        &proc_rt,
        &custom_prof,
        AiFeatureKind::Summarize,
        &AiFeatureOptions::default(),
        "hello".into(),
        binding,
        1,
        1,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        AiEndpointClass::Loopback,
        AiUiLanguage::Japanese,
    )
    .expect("stage");
    assert!(ctrl.pending_approval.is_some());
    ctrl.on_profile_changed(&proc_rt);
    assert!(ctrl.pending_approval.is_none());
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
}

// ============================================================================
// Phase 8-5-3-R2 Regression Tests (R2-H01, R2-H02, V-01, V-02, V-03, V-04)
// ============================================================================

/// R2-H01: Shared data (`AiBudgetedStr`) and its `AiBudgetLease` have strictly identical
/// lifetimes across GUI approval, background worker, channel, AI OFF, window close,
/// receiver drop, error, and worker panic.
#[test]
fn p8_5_3_r2_h01_shared_data_lease_lifetime_across_worker_channel_cancel_and_panic() {
    use crate::ai_features::{
        AiFeatureKind, AiFeatureOptions, AiUiLanguage, AiWindowController,
        extract_target_text_and_binding_checked,
    };
    use crate::{App, CommandArgs, CommandId, Mode};
    use momiji_core::{BytePos, Selection};

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);

    let mut app = App::new();
    let payload = "A".repeat(48 * 1024); // 48 KiB
    let doc = app.create_document(&payload).expect("doc");
    let view = app.add_view(doc, Mode::Text).expect("view");
    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(payload.len()),
        }]),
    )
    .expect("select");

    let profile = AiConnectionProfile::new(
        "r2-h01",
        "Local",
        "http://127.0.0.1:11434/v1",
        "llama3.2",
        false,
    )
    .expect("profile");

    let extracted = extract_target_text_and_binding_checked(
        &app,
        view,
        AiFeatureKind::Summarize,
        &AiFeatureOptions::default(),
        AI_MAX_INPUT_BYTES,
        AiUiLanguage::Japanese,
        proc_rt.runtime(),
    )
    .expect("extract");
    let source_bytes = extracted.text.len();
    assert_eq!(source_bytes, 48 * 1024);

    let mut ctrl = AiWindowController::new(1);
    let req_id = ctrl
        .stage_pending_approval_from_extracted(
            &proc_rt,
            &profile,
            AiFeatureKind::Summarize,
            &AiFeatureOptions::default(),
            extracted,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            AiEndpointClass::Loopback,
            AiUiLanguage::Japanese,
        )
        .expect("stage");

    let approval = Arc::clone(ctrl.pending_approval.as_ref().expect("pending"));
    // Approve & move to active in runtime (mirrors `ai_approve_and_send`).
    {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.approve_and_enqueue(req_id, approval.snapshot_digest, Instant::now())
            .expect("approve");
        rt.start_next_queued(Instant::now())
            .expect("start")
            .expect("dequeued");
    }
    ctrl.active_request_id = Some(req_id);
    drop(ctrl.pending_approval.take());

    // Exact ownership pattern of `native/ai_panel.rs`: worker holds `approval.source_text.clone()`
    // (`AiBudgetedStr`), while GUI poller holds `approval` and channel `rx`.
    let worker_source = approval.source_text.clone();
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let entered_w = Arc::clone(&entered);
    let release_w = Arc::clone(&release);
    let (tx, rx) = std::sync::mpsc::channel::<AiBudgetedStr>();

    proc_rt
        .spawn_tracked_worker(req_id, move |_rt, _lease| {
            entered_w.wait();
            release_w.wait();
            // Worker uses `worker_source` after GUI task / AI OFF / window close already dropped.
            assert_eq!(worker_source.len(), 48 * 1024);
            let _ = tx.send(worker_source);
        })
        .expect("spawn worker");

    entered.wait();

    // 1. Drop GUI poller's `approval` and channel receiver `rx` BEFORE worker finishes.
    drop(approval);
    drop(rx);
    assert!(
        proc_rt.runtime().lock().unwrap().ui_reserved_bytes() >= source_bytes,
        "R2-H01: dropping GUI approval & rx must NOT release source_text lease while worker holds it"
    );

    // 2. Toggle AI OFF & close window while worker still holds `worker_source`.
    ctrl.on_ai_disabled(&proc_rt);
    ctrl.on_window_closed(&proc_rt);
    assert!(
        proc_rt.runtime().lock().unwrap().ui_reserved_bytes() >= source_bytes,
        "R2-H01: AI OFF and window close must NOT release source_text lease while worker holds it"
    );

    // 3. Re-enable AI and attempt an allocation that ignores the worker-held reservation -> MUST fail.
    {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.set_ai_enabled(true);
        let avail = rt.available_budget_bytes();
        assert!(
            matches!(
                rt.reserve_ui_bytes(avail + 1),
                Err(AiRuntimeError::BudgetExceeded { .. })
            ),
            "R2-H01: allocations exceeding remaining 8 MiB (accounting for worker-held source_text) must fail"
        );
    }

    // 4. Release worker -> receiver is already dropped so `tx.send` drops `worker_source` on worker exit.
    release.wait();
    let report = proc_rt.shutdown_with_timeout(Duration::from_secs(3));
    assert!(report.all_finished());
    assert_eq!(
        proc_rt.runtime().lock().unwrap().ui_reserved_bytes(),
        0,
        "R2-H01: lease must be released exactly once after worker real exit"
    );
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );

    // 5. Panic safety: worker panicking while holding `AiBudgetedStr` must still release lease cleanly.
    let proc_rt2 = AiProcessRuntime::new_isolated_for_test();
    proc_rt2.runtime().lock().unwrap().set_ai_enabled(true);
    let panic_text = AiBudgetedStr::from_str_checked(proc_rt2.runtime(), &"P".repeat(16 * 1024))
        .expect("panic text");
    assert_eq!(
        proc_rt2.runtime().lock().unwrap().ui_reserved_bytes(),
        16 * 1024
    );
    proc_rt2
        .spawn_tracked_aux_worker("r2-h01-panic", move || {
            let _held = panic_text;
            panic!("simulated worker panic");
        })
        .expect("spawn panic worker");
    let report2 = proc_rt2.shutdown_with_timeout(Duration::from_secs(3));
    assert!(report2.all_finished());
    assert_eq!(proc_rt2.runtime().lock().unwrap().ui_reserved_bytes(), 0);
    assert_eq!(
        proc_rt2.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
}

/// R2-H02: `reconstruct_live_verification_context` computes SHA-256 directly over
/// `Snapshot::chunks()` with 0 B text duplication, 0 `Snapshot::text()` calls, exact
/// multi-chunk UTF-8/emoji parity, works under exhausted 8 MiB budget, and sends 0 HTTP bytes
/// when re-verification fails.
#[test]
fn p8_5_3_r2_h02_live_reverify_chunk_hash_zero_copy_utf8_and_exhausted_budget() {
    use crate::ai_features::{
        AiInputScope, reconstruct_live_verification_context, sha256_snapshot_range,
    };
    use crate::{App, CommandArgs, CommandId, Mode};
    use momiji_core::{BytePos, Selection};

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);

    let mut app = App::new();
    // Multi-chunk Japanese + 4-byte emoji document (~40 KiB, spans multiple rope chunks).
    let unit = "日本語テスト🍁絵文字😀境界確認\n";
    let mut doc_text = String::new();
    while doc_text.len() < 40 * 1024 {
        doc_text.push_str(unit);
    }
    let doc = app.create_document(&doc_text).expect("doc");
    let view = app.add_view(doc, Mode::Text).expect("view");
    let snap = app.snapshot(view).expect("snap");

    // 1. Compare chunk-streaming SHA-256 against `snap.text()` SHA-256 across mid-chunk ranges.
    let start_b = unit.len() * 3;
    let end_b = unit.len() * 500;
    let expected_slice = snap.text(BytePos(start_b)..BytePos(end_b)).expect("slice");
    let chunk_sha = sha256_snapshot_range(&snap, BytePos(start_b)..BytePos(end_b)).expect("sha");
    assert_eq!(chunk_sha, sha256_bytes(expected_slice.as_bytes()));

    // Non-UTF-8 boundary MUST fail closed.
    assert!(sha256_snapshot_range(&snap, BytePos(1)..BytePos(end_b)).is_none());

    // 2. Exhaust 8 MiB budget down to 0 available bytes -> `reconstruct_live_verification_context`
    //    MUST still succeed with 0 allocations and 0 `Snapshot::text()` calls!
    let mut settings = AiSettings::new_disabled();
    settings.enabled = true;
    let profile = AiConnectionProfile::new(
        "r2-h02",
        "Local",
        "http://127.0.0.1:11434/v1",
        "llama3.2",
        false,
    )
    .expect("profile");
    settings.add_profile(profile).expect("add");
    settings.active_profile_id = Some("r2-h02".into());

    app.dispatch(
        view,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(start_b),
            head: BytePos(end_b),
        }]),
    )
    .expect("select");

    let rem = proc_rt.runtime().lock().unwrap().available_budget_bytes();
    let _full_blocker = AiBudgetLease::acquire(proc_rt.runtime(), rem).expect("exhaust 8 MiB");
    assert_eq!(
        proc_rt.runtime().lock().unwrap().available_budget_bytes(),
        0
    );

    let instr = "要約して";
    let instr_sha = sha256_bytes(instr.as_bytes());
    let live = reconstruct_live_verification_context(
        &app,
        view,
        AiInputScope::Selection,
        instr_sha,
        instr,
        &settings,
        proc_rt.runtime(),
    )
    .expect("chunk-streaming reverify must succeed even at 0 available budget");
    assert_eq!(live.target_binding.source_sha256, chunk_sha);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().available_budget_bytes(),
        0,
        "R2-H02: chunk-streaming reverify must not alter or leak 8 MiB budget"
    );

    // 3. Exact 64 KiB boundary (65,536 B allowed; 65,537 B rejected) & profile-specific cap (16 KiB).
    let text_64k_plus = "x".repeat(AI_MAX_INPUT_BYTES + 1);
    let doc_64k = app.create_document(&text_64k_plus).expect("doc64k");
    let view_64k = app.add_view(doc_64k, Mode::Text).expect("view64k");

    app.dispatch(
        view_64k,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(AI_MAX_INPUT_BYTES),
        }]),
    )
    .expect("sel 64k");
    let live_64k = reconstruct_live_verification_context(
        &app,
        view_64k,
        AiInputScope::Selection,
        instr_sha,
        instr,
        &settings,
        proc_rt.runtime(),
    )
    .expect("exact 64 KiB must succeed");
    assert_eq!(
        live_64k.target_binding.source_sha256,
        sha256_bytes(&text_64k_plus.as_bytes()[..AI_MAX_INPUT_BYTES])
    );

    app.dispatch(
        view_64k,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(AI_MAX_INPUT_BYTES + 1),
        }]),
    )
    .expect("sel 64k+1");
    assert_eq!(
        reconstruct_live_verification_context(
            &app,
            view_64k,
            AiInputScope::Selection,
            instr_sha,
            instr,
            &settings,
            proc_rt.runtime(),
        ),
        Err(AiInvalidationReason::TargetBindingMismatch)
    );

    // Profile cap = 16 KiB -> 16 KiB + 1 B rejected.
    settings.profiles[0].max_input_bytes = 16 * 1024;
    app.dispatch(
        view_64k,
        CommandId::SetSelection,
        CommandArgs::Selections(vec![Selection {
            anchor: BytePos(0),
            head: BytePos(16 * 1024 + 1),
        }]),
    )
    .expect("sel 16k+1");
    assert_eq!(
        reconstruct_live_verification_context(
            &app,
            view_64k,
            AiInputScope::Selection,
            instr_sha,
            instr,
            &settings,
            proc_rt.runtime(),
        ),
        Err(AiInvalidationReason::TargetBindingMismatch)
    );

    drop(_full_blocker);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
}

/// V-01: Auxiliary workers (`AI_MAX_AUX_WORKERS = 2`) are strictly counted inside the global
/// `AI_MAX_FINISHING = 8` worker cap, never deadlock when spawning nested DNS / models fetches,
/// and linearize with `shutdown_with_timeout`.
#[test]
fn p8_5_3_r2_v01_aux_workers_global_cap_nested_dns_and_shutdown_linearization() {
    assert_eq!(AI_MAX_AUX_WORKERS, 2);
    assert_eq!(AI_MAX_FINISHING, 8);

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);

    // 1. Spawn 2 concurrent aux workers that each spawn a nested DNS worker and wait for it
    //    (matching real `momiji-ai-prep` / `momiji-ai-models` lifetime):
    //    total = 2 aux + 2 dns + 1 models = 5 <= 8, ZERO deadlock!
    let dns_ready = Arc::new(Barrier::new(3));
    let dns_release = Arc::new(Barrier::new(3));
    let aux_release = Arc::new(Barrier::new(3));

    for i in 0..AI_MAX_AUX_WORKERS {
        let rt_c = Arc::clone(&proc_rt);
        let ready_c = Arc::clone(&dns_ready);
        let rel_c = Arc::clone(&dns_release);
        let aux_rel_c = Arc::clone(&aux_release);
        proc_rt
            .spawn_tracked_aux_worker(&format!("v01-aux-{i}"), move || {
                let r1 = Arc::clone(&ready_c);
                let r2 = Arc::clone(&rel_c);
                rt_c.spawn_tracked_dns_worker(move || {
                    r1.wait();
                    r2.wait();
                })
                .expect("nested DNS worker must not deadlock");
                aux_rel_c.wait();
            })
            .expect("aux within cap must succeed");
    }
    dns_ready.wait();

    // 3rd aux worker MUST be rejected with `AuxWorkerBusy { max: 2 }`.
    assert_eq!(
        proc_rt.spawn_tracked_aux_worker("v01-aux-over", || {}),
        Err(AiRuntimeError::AuxWorkerBusy {
            max: AI_MAX_AUX_WORKERS
        })
    );

    // Models fetch can still be acquired concurrently (total 2 aux + 2 dns + 1 models = 5 <= 8).
    let models_lease = proc_rt
        .begin_models_fetch("v01-prof")
        .expect("nested models fetch must succeed");
    assert_eq!(proc_rt.tracked_aux_worker_count(), 2);
    assert_eq!(proc_rt.tracked_dns_worker_count(), 2);
    drop(models_lease);

    dns_release.wait();
    aux_release.wait();
    let report = proc_rt.shutdown_with_timeout(Duration::from_secs(3));
    assert!(report.all_finished());
    assert_eq!(report.remaining_aux_workers, 0);
    assert_eq!(report.remaining_dns_workers, 0);
    assert!(!report.remaining_models_fetch);

    // After shutdown starts, new aux worker admission is strictly rejected.
    assert_eq!(
        proc_rt.spawn_tracked_aux_worker("v01-after-shutdown", || {}),
        Err(AiRuntimeError::ShuttingDown)
    );
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
}

/// V-02: Deterministic Barrier-controlled race between `live_ctx_provider()` snapshot and
/// `try_atomic_consume_for_send()` across all 9 invalidation causes -> strictly 0 HTTP bytes sent.
#[test]
fn p8_5_3_r2_v02_live_invalidation_vs_atomic_consume_race_zero_http_send() {
    use crate::ai_features::{
        AiFeatureKind, AiFeatureOptions, AiLiveTargetTracker, AiUiLanguage, AiWindowController,
    };

    #[derive(Clone, Copy)]
    enum Cause {
        SelectionChange,
        DocEdit,
        TabSwitch,
        TabClose,
        SaveAs,
        InstructionChange,
        ProfileChange,
        CredentialChange,
        AiOff,
        WindowClose,
    }

    let causes = [
        Cause::SelectionChange,
        Cause::DocEdit,
        Cause::TabSwitch,
        Cause::TabClose,
        Cause::SaveAs,
        Cause::InstructionChange,
        Cause::ProfileChange,
        Cause::CredentialChange,
        Cause::AiOff,
        Cause::WindowClose,
    ];

    for (idx, cause) in causes.into_iter().enumerate() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let http_bytes_received = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let bytes_s = Arc::clone(&http_bytes_received);
        let stop_s = Arc::clone(&stop);
        listener.set_nonblocking(true).expect("nb");
        let server_th = std::thread::spawn(move || {
            use std::io::Read;
            while !stop_s.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let mut buf = [0u8; 4096];
                        if let Ok(n) = stream.read(&mut buf)
                            && n > 0
                        {
                            bytes_s.fetch_add(n, Ordering::SeqCst);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let proc_rt = AiProcessRuntime::new_isolated_for_test();
        proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
        let profile = AiConnectionProfile::new(
            format!("v02-{idx}"),
            "Local",
            &format!("http://127.0.0.1:{port}/v1"),
            "llama3.2",
            false,
        )
        .expect("profile")
        .with_stream(false);

        let binding = AiTargetBinding {
            doc_id: 77,
            view_id: 88,
            revision: 1,
            save_path_gen: 0,
            range_start: 0,
            range_end: 5,
            source_sha256: sha256_bytes(b"hello"),
        };
        let mut ctrl = AiWindowController::new(1);
        let req_id = ctrl
            .stage_pending_approval(
                &proc_rt,
                &profile,
                AiFeatureKind::Proofread,
                &AiFeatureOptions::default(),
                "hello".into(),
                binding.clone(),
                1,
                1,
                vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                AiEndpointClass::Loopback,
                AiUiLanguage::Japanese,
            )
            .expect("stage");

        let approval = Arc::clone(ctrl.pending_approval.as_ref().unwrap());
        let cancel_flag = {
            let mut rt = proc_rt.runtime().lock().unwrap();
            rt.approve_and_enqueue(req_id, approval.snapshot_digest, Instant::now())
                .expect("approve");
            rt.start_next_queued(Instant::now())
                .expect("start")
                .expect("dequeued")
                .1
        };
        let initial_live = {
            let rt = proc_rt.runtime().lock().unwrap();
            AiLiveVerificationContext {
                ai_enabled: true,
                ai_enable_generation: rt.ai_enable_generation(),
                profile_id: profile.id.clone(),
                profile_generation: rt.profile_generation(),
                credential_generation: rt.credential_generation(),
                model: profile.model.clone(),
                normalized_url: profile.base_url.chat_completions_url(),
                target_binding: binding,
            }
        };
        let tracker = AiLiveTargetTracker::new_valid(initial_live);
        let tracker_w = tracker.clone();
        drop(ctrl.pending_approval.take());
        drop(approval);
        ctrl.active_request_id = Some(req_id);
        ctrl.active_cancel_flag = Some(Arc::clone(&cancel_flag));
        ctrl.active_live_tracker = Some(tracker);
        ctrl.phase = crate::ai_features::AiPanelPhase::Running;

        // Deterministic Barrier right AFTER `live_ctx_provider()` cloned the old valid live context
        // and right BEFORE `try_atomic_consume_for_send()` locks `AiRuntime`.
        let b_enter = Arc::new(Barrier::new(2));
        let b_resume = Arc::new(Barrier::new(2));
        let b_enter_w = Arc::clone(&b_enter);
        let b_resume_w = Arc::clone(&b_resume);
        let gates = PreSendTestGates::new(Arc::new(move |pt| {
            if pt == PreSendGatePoint::AfterLiveContextSnapshotBeforeConsume {
                b_enter_w.wait();
                b_resume_w.wait();
            }
        }));
        let (resolver, _) = CountingDnsResolver::new(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        let provider = OpenAiCompatProvider::new()
            .with_dns_resolver(resolver)
            .with_test_gates(gates);
        let creds = InMemoryCredentialStore::new();
        let proc_rt_w = Arc::clone(&proc_rt);
        let proc_rt_ctx = Arc::clone(&proc_rt);
        let cancel_w = Arc::clone(&cancel_flag);
        let (tx, rx) = std::sync::mpsc::channel();

        proc_rt
            .spawn_tracked_worker(req_id, move |_rt, _lease| {
                let res = provider.execute_approved_chat_completion(
                    &proc_rt_w,
                    req_id,
                    &move || tracker_w.snapshot_for_worker(proc_rt_ctx.runtime()),
                    &creds,
                    &cancel_w,
                );
                let _ = tx.send(res);
            })
            .expect("spawn");

        // Wait until worker has ALREADY cloned the old valid live context!
        b_enter.wait();

        // Inject invalidation on GUI thread right before worker acquires `AiRuntime` lock.
        match cause {
            Cause::SelectionChange | Cause::TabSwitch | Cause::InstructionChange => {
                ctrl.invalidate_pending_and_inflight_target(&proc_rt);
            }
            Cause::TabClose => ctrl.on_tab_closed(&proc_rt, 88),
            Cause::DocEdit => ctrl.on_document_changed(&proc_rt, 77),
            Cause::SaveAs => ctrl.on_save_as_completed(&proc_rt, 77),
            Cause::ProfileChange => ctrl.on_profile_changed(&proc_rt),
            Cause::CredentialChange => ctrl.on_credential_changed(&proc_rt),
            Cause::AiOff => ctrl.on_ai_disabled(&proc_rt),
            Cause::WindowClose => ctrl.on_window_closed(&proc_rt),
        }

        // Let worker proceed to `try_atomic_consume_for_send`.
        b_resume.wait();

        let res = rx.recv().expect("worker result");
        assert!(
            res.is_err(),
            "V-02: cause #{idx} invalidated after live snapshot must fail closed before HTTP send"
        );
        assert_eq!(
            http_bytes_received.load(Ordering::SeqCst),
            0,
            "V-02: cause #{idx} must send strictly 0 HTTP bytes"
        );

        let report = proc_rt.shutdown_with_timeout(Duration::from_secs(3));
        assert!(report.all_finished());
        assert_eq!(
            proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
            0
        );
        stop.store(true, Ordering::SeqCst);
        let _ = server_th.join();
    }
}

/// V-03: `cached_models_shared()` returns a budget-bound `AiBudgetedModels` handle whose cache
/// reservation remains active until the last GUI/shared owner drops—even across cache clear,
/// AI OFF, profile/credential changes, and cache replacement (old + new coexistence).
#[test]
fn p8_5_3_r2_v03_models_cache_shared_lifetime_and_coexistence_accounting() {
    let server = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
        Box::pin(async move {
            let body = r#"{"data":[{"id":"model-alpha-001"},{"id":"model-beta-002"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        })
    });
    let profile = AiConnectionProfile::new("v03", "Local", &server.base_url(), "m", false).unwrap();
    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
    let provider = OpenAiCompatProvider::new();
    let creds = InMemoryCredentialStore::new();

    // 1. Fetch models -> verify 0-byte request body and positive cache reservation.
    let outcome = provider
        .fetch_models_managed(&proc_rt, &profile, &creds)
        .expect("fetch 1");
    assert_eq!(outcome, ModelsApplyOutcome::Applied);
    assert!(server.last_request_body().unwrap().is_empty());

    let gui_snap_1 = proc_rt.runtime().lock().unwrap().cached_models_shared();
    let cache1_bytes = gui_snap_1.reserved_bytes();
    assert!(cache1_bytes > 0);
    assert_eq!(
        proc_rt
            .runtime()
            .lock()
            .unwrap()
            .models_cache_reserved_bytes(),
        cache1_bytes
    );

    // 2. Replace cache via a second fetch while `gui_snap_1` is STILL held -> both old + new reserved!
    let outcome2 = provider
        .fetch_models_managed(&proc_rt, &profile, &creds)
        .expect("fetch 2");
    assert_eq!(outcome2, ModelsApplyOutcome::Applied);
    let gui_snap_2 = proc_rt.runtime().lock().unwrap().cached_models_shared();
    let cache2_bytes = gui_snap_2.reserved_bytes();
    assert_eq!(
        proc_rt
            .runtime()
            .lock()
            .unwrap()
            .models_cache_reserved_bytes(),
        cache1_bytes + cache2_bytes,
        "V-03: old + new caches coexisting in GUI must BOTH remain reserved"
    );

    // 3. Clear cache / AI OFF / profile & credential bumps while `gui_snap_1` & `gui_snap_2` are held.
    {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.clear_cached_models();
        rt.bump_profile_generation();
        rt.bump_credential_generation();
        rt.set_ai_enabled(false);
        assert_eq!(
            rt.models_cache_reserved_bytes(),
            cache1_bytes + cache2_bytes,
            "V-03: clearing/disabling must NOT release cache budget while shared handles are alive"
        );
        // Re-enable and verify 8 MiB admission respects the held cache bytes.
        rt.set_ai_enabled(true);
        let avail = rt.available_budget_bytes();
        assert!(matches!(
            rt.reserve_ui_bytes(avail + 1),
            Err(AiRuntimeError::BudgetExceeded { .. })
        ));
    }

    // 4. Drop `gui_snap_1` -> releases ONLY `cache1_bytes`.
    drop(gui_snap_1);
    assert_eq!(
        proc_rt
            .runtime()
            .lock()
            .unwrap()
            .models_cache_reserved_bytes(),
        cache2_bytes
    );

    // 5. Drop `gui_snap_2` -> releases `cache2_bytes`; dynamic budget returns to exact 0 B.
    drop(gui_snap_2);
    assert_eq!(
        proc_rt
            .runtime()
            .lock()
            .unwrap()
            .models_cache_reserved_bytes(),
        0
    );
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
}

/// V-04: Diff, proposal, and channel budget transfer has zero lease gap, zero `String -> Arc<str>`
/// coexistence copy, cleans up cleanly on channel send failure / budget failure, and keeps old
/// proposal budget alive while a render snapshot holds `Arc<AiProposalRecord>`.
#[test]
fn p8_5_3_r2_v04_diff_proposal_channel_transfer_coexistence_and_error_cleanup() {
    use crate::ai_features::{
        AiFeatureKind, AiProposalDiffView, AiProposalRecord, compute_ai_proposal_diff_with_lease,
    };

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);

    // 1. Diff computation returns `AiBudgeted<AiProposalDiffView>` with zero-gap lease transfer.
    let diff = compute_ai_proposal_diff_with_lease(
        proc_rt.runtime(),
        "line 1\nline 2\n",
        "line 1\nline 2 modified\n",
        None,
    )
    .expect("diff");
    let diff_bytes = diff.reserved_bytes();
    assert!(diff_bytes > 0);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().ui_reserved_bytes(),
        diff_bytes
    );

    // 2. Exhaust remaining budget so `AiBudgetedStr::from_string_checked` fails -> dropping `diff`
    //    leaves 0 leak.
    let rem = proc_rt.runtime().lock().unwrap().available_budget_bytes();
    let blocker = AiBudgetLease::acquire(proc_rt.runtime(), rem).expect("fill");
    let err = AiBudgetedStr::from_string_checked(proc_rt.runtime(), "overflow".to_owned());
    assert!(matches!(err, Err(AiRuntimeError::BudgetExceeded { .. })));
    drop(diff);
    drop(blocker);
    assert_eq!(proc_rt.runtime().lock().unwrap().ui_reserved_bytes(), 0);

    // 3. Channel send failure (receiver dropped early) drops `AiBudgetedStr` + `AiBudgeted<Diff>`
    //    and releases every byte immediately.
    let (tx, rx) =
        std::sync::mpsc::channel::<(AiBudgetedStr, AiBudgeted<AiProposalDiffView>, AiBudgetLease)>(
        );
    drop(rx);
    let prop_str =
        AiBudgetedStr::from_string_checked(proc_rt.runtime(), "X".repeat(32 * 1024)).expect("str");
    let diff2 = compute_ai_proposal_diff_with_lease(proc_rt.runtime(), "a", "b", None).expect("d2");
    let meta = AiBudgetLease::acquire(proc_rt.runtime(), AiProposalRecord::metadata_budget_bytes())
        .expect("meta");
    assert!(proc_rt.runtime().lock().unwrap().ui_reserved_bytes() > 32 * 1024);
    assert!(tx.send((prop_str, diff2, meta)).is_err());
    assert_eq!(
        proc_rt.runtime().lock().unwrap().ui_reserved_bytes(),
        0,
        "V-04: failed channel send must drop and release all budgeted payloads"
    );

    // 4. Render snapshot holding `Arc<AiProposalRecord>` keeps its budget alive after replacement.
    let src = AiBudgetedStr::from_str_checked(proc_rt.runtime(), "old source").expect("src");
    let prop_text =
        AiBudgetedStr::from_str_checked(proc_rt.runtime(), &"Y".repeat(24 * 1024)).expect("prop");
    let diff3 = compute_ai_proposal_diff_with_lease(proc_rt.runtime(), "old source", "new", None)
        .expect("d3");
    let meta3 =
        AiBudgetLease::acquire(proc_rt.runtime(), AiProposalRecord::metadata_budget_bytes())
            .expect("m3");
    let rec = Arc::new(AiProposalRecord {
        request_id: 1,
        proposal_id: 1,
        feature: AiFeatureKind::Proofread,
        profile_id: "v04".into(),
        ai_enable_generation: 1,
        profile_generation: 0,
        save_path_generation: 0,
        target_binding: AiTargetBinding {
            doc_id: 1,
            view_id: 1,
            revision: 1,
            save_path_gen: 0,
            range_start: 0,
            range_end: 10,
            source_sha256: sha256_bytes(b"old source"),
        },
        source_text: src,
        proposed_text: prop_text,
        completed_normally: true,
        superseded: false,
        diff_view: Some(diff3),
        applied: false,
        _budget_lease: Some(meta3),
    });
    let render_ref = Arc::clone(&rec);
    let held_bytes = proc_rt.runtime().lock().unwrap().ui_reserved_bytes();
    assert!(held_bytes >= 24 * 1024);

    // Drop controller's reference while render snapshot still holds `render_ref`.
    drop(rec);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().ui_reserved_bytes(),
        held_bytes,
        "V-04: proposal budget must stay active while render snapshot holds Arc"
    );
    drop(render_ref);
    assert_eq!(proc_rt.runtime().lock().unwrap().ui_reserved_bytes(), 0);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
}

#[test]
fn p8_5_4_r2_sse_preview_slot_budget_tab_close_and_runtime_isolation() {
    use crate::ai_features::{
        AiFeatureKind, AiFeatureOptions, AiLiveTargetTracker, AiPanelPhase, AiStreamPreviewSlot,
        AiUiLanguage, AiWindowController,
    };
    use crate::ai_runtime::{
        AI_RUNTIME_MAX_BUDGET_BYTES, AiBudgetLease, AiLiveVerificationContext, AiTargetBinding,
    };
    use crate::mount_runtime::{MOUNT_MAX_MANAGEMENT_BYTES, MountRuntime, MountSubmitOutcome};
    use crate::sync_runtime::{SYNC_MAX_MANAGEMENT_BYTES, SubmitOutcome, SyncRuntime};
    use momiji_storage::SyncService;
    use std::net::{IpAddr, Ipv4Addr};
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    let proc_rt = AiProcessRuntime::new_isolated_for_test();
    proc_rt.runtime().lock().unwrap().set_ai_enabled(true);

    // 1. AiStreamPreviewSlot: 8 MiB budget pre-reservation, single-slot latest overwrite,
    //    coexistence accounting, safe skip on budget exhaustion, zero leak on clear/drop.
    let slot = AiStreamPreviewSlot::new();
    let payload1 = "第1段階🌸".repeat(512);
    slot.update(proc_rt.runtime(), &payload1);
    let rev1_bytes = proc_rt.runtime().lock().unwrap().ui_reserved_bytes();
    assert!(rev1_bytes >= payload1.len());

    let (r1, held1) = slot.latest_if_newer(0).expect("rev1 present");
    assert_eq!(r1, 1);
    assert_eq!(held1.as_str(), payload1);
    assert!(slot.latest_if_newer(r1).is_none(), "no duplicate delivery");

    // Overwrite while UI holds `held1`: both old (UI) and new (slot) coexist in 8 MiB budget.
    let payload2 = "第2段階🍁".repeat(1024);
    slot.update(proc_rt.runtime(), &payload2);
    let coexist_bytes = proc_rt.runtime().lock().unwrap().ui_reserved_bytes();
    assert!(
        coexist_bytes >= payload1.len() + payload2.len(),
        "coexistence of UI-held preview and slot preview must both be accounted"
    );
    drop(held1);
    let after_drop1 = proc_rt.runtime().lock().unwrap().ui_reserved_bytes();
    assert!(after_drop1 < coexist_bytes && after_drop1 >= payload2.len());

    // Exhaust remaining budget so preview update safely skips without allocating unbounded buffer.
    let rem = {
        let rt = proc_rt.runtime().lock().unwrap();
        AI_RUNTIME_MAX_BUDGET_BYTES.saturating_sub(rt.reserved_bytes())
    };
    let filler = AiBudgetLease::acquire(proc_rt.runtime(), rem).expect("fill budget");
    let before_skip_rev = slot.latest_if_newer(0).map(|(r, _)| r).unwrap_or(0);
    slot.update(proc_rt.runtime(), "予算超過時スキップ対象");
    let after_skip_rev = slot.latest_if_newer(0).map(|(r, _)| r).unwrap_or(0);
    assert_eq!(
        before_skip_rev, after_skip_rev,
        "preview update must safely skip when 8 MiB budget is exhausted"
    );
    drop(filler);
    slot.clear();
    assert_eq!(proc_rt.runtime().lock().unwrap().ui_reserved_bytes(), 0);

    // 2. on_tab_closed: closing an UNRELATED tab B must NOT invalidate tab A's in-flight request
    //    or its live tracker; closing matching tab A MUST immediately cancel & clear streaming_text.
    let profile = AiConnectionProfile::new(
        "local-r2".to_owned(),
        "Local R2".to_owned(),
        "http://127.0.0.1:11434/v1",
        "llama3.2",
        false,
    )
    .expect("profile");
    let binding_a = AiTargetBinding {
        doc_id: 10,
        view_id: 100,
        revision: 1,
        save_path_gen: 0,
        range_start: 0,
        range_end: 6,
        source_sha256: sha256_bytes("本文A".as_bytes()),
    };
    let mut ctrl = AiWindowController::new(1);
    let req_id = ctrl
        .stage_pending_approval(
            &proc_rt,
            &profile,
            AiFeatureKind::Summarize,
            &AiFeatureOptions::default(),
            "本文A".to_owned(),
            binding_a.clone(),
            1,
            1,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            AiEndpointClass::Loopback,
            AiUiLanguage::Japanese,
        )
        .expect("stage");
    let digest = ctrl.pending_approval.as_ref().unwrap().snapshot_digest;
    let cancel_flag = {
        let mut rt = proc_rt.runtime().lock().unwrap();
        rt.approve_and_enqueue(req_id, digest, Instant::now())
            .expect("enqueue");
        let (started_id, flag) = rt.start_next_queued(Instant::now()).unwrap().unwrap();
        assert_eq!(started_id, req_id);
        assert_eq!(rt.active_request_view_id(req_id), Some(100));
        flag
    };
    drop(ctrl.pending_approval.take());
    let live_ctx = AiLiveVerificationContext {
        ai_enabled: true,
        ai_enable_generation: 1,
        profile_id: profile.id.clone(),
        profile_generation: 0,
        credential_generation: 0,
        model: profile.model.clone(),
        normalized_url: profile.base_url.canonical_base().to_owned(),
        target_binding: binding_a,
    };
    let tracker = AiLiveTargetTracker::new_valid(live_ctx);
    ctrl.active_request_id = Some(req_id);
    ctrl.active_cancel_flag = Some(Arc::clone(&cancel_flag));
    ctrl.active_live_tracker = Some(tracker.clone());
    ctrl.streaming_text =
        Some(AiBudgetedStr::from_str_checked(proc_rt.runtime(), "受信中A").expect("stream"));
    ctrl.phase = AiPanelPhase::Running;

    // Close unrelated tab B (view_id = 200) -> tab A must remain active and valid!
    ctrl.on_tab_closed(&proc_rt, 200);
    assert_eq!(ctrl.active_request_id, Some(req_id));
    assert!(!cancel_flag.load(Ordering::SeqCst));
    assert!(ctrl.streaming_text.is_some());
    assert!(tracker.snapshot_for_worker(proc_rt.runtime()).ai_enabled);

    // Close matching tab A (view_id = 100) -> tab A must be cancelled, invalidated, and cleared!
    ctrl.on_tab_closed(&proc_rt, 100);
    assert_eq!(ctrl.active_request_id, None);
    assert!(cancel_flag.load(Ordering::SeqCst));
    assert!(ctrl.streaming_text.is_none());
    assert!(!tracker.snapshot_for_worker(proc_rt.runtime()).ai_enabled);
    proc_rt.runtime().lock().unwrap().release_finished(req_id);
    assert_eq!(proc_rt.runtime().lock().unwrap().ui_reserved_bytes(), 0);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );

    // 3. Independent budget isolation across AiRuntime (8 MiB), SyncRuntime (16 MiB), MountRuntime (4 MiB).
    let mut sync_rt = SyncRuntime::default();
    assert!(sync_rt.set_protected_paths(Vec::new()));
    let mut mount_rt = MountRuntime::new();
    let sync_out = sync_rt.submit_root_registration(
        &PathBuf::from("/nonexistent/r2_sync_unit"),
        Some("R2Unit"),
        SyncService::ICloudDrive,
    );
    assert!(matches!(sync_out, SubmitOutcome::Started(_)));
    let mount_out = mount_rt.submit_probe(
        PathBuf::from("/nonexistent/r2_mount_unit.txt"),
        None,
        true,
        Instant::now(),
    );
    assert!(matches!(mount_out, MountSubmitOutcome::Started(_)));
    let sync_before = sync_rt.reserved_bytes();
    let mount_before = mount_rt.reserved_bytes();
    let mount_req_before = mount_rt.request_charge_bytes();
    assert!(sync_before > sync_rt.base_bytes() && sync_before <= SYNC_MAX_MANAGEMENT_BYTES);
    assert!(mount_req_before > 0 && mount_before <= MOUNT_MAX_MANAGEMENT_BYTES);

    // Charge & release AI runtime budget -> SyncRuntime & MountRuntime bytes remain identical.
    let ai_lease = AiBudgetLease::acquire(proc_rt.runtime(), 1024 * 1024).expect("ai 1MiB");
    assert_eq!(sync_rt.reserved_bytes(), sync_before);
    assert_eq!(mount_rt.reserved_bytes(), mount_before);
    assert_eq!(mount_rt.request_charge_bytes(), mount_req_before);
    drop(ai_lease);
    assert_eq!(
        proc_rt.runtime().lock().unwrap().dynamic_reserved_bytes(),
        0
    );
    assert_eq!(sync_rt.reserved_bytes(), sync_before);
    assert_eq!(mount_rt.reserved_bytes(), mount_before);
}

/// Phase 9-3-R1 (P93-IA-01/02): a key in the store belongs to the profile it was saved for.
mod p9_3_r1_profile_keys {
    use super::*;
    use crate::ai_settings::validate_profile_id;

    fn key(text: &str) -> SecretString {
        SecretString::new(text.to_owned()).unwrap()
    }

    /// A store that keeps keys but refuses to delete and to say whether one exists.
    struct Stubborn(InMemoryCredentialStore);
    impl CredentialStore for Stubborn {
        fn set_secret(&self, id: &str, secret: &SecretString) -> Result<(), CredentialError> {
            self.0.set_secret(id, secret)
        }
        fn get_secret(&self, id: &str) -> Result<Option<SecretString>, CredentialError> {
            self.0.get_secret(id)
        }
        fn delete_secret(&self, _: &str) -> Result<(), CredentialError> {
            Err(CredentialError::BackendFailure("synthetic".to_owned()))
        }
        fn has_secret(&self, _: &str) -> Result<bool, CredentialError> {
            Err(CredentialError::BackendFailure("synthetic".to_owned()))
        }
    }

    /// Keys of every id that earlier versions gave out.
    fn old_keys(store: &dyn CredentialStore) {
        for i in 1..=AI_MAX_PROFILES * 2 {
            store
                .set_secret(&format!("local-{i}"), &key("synthetic-old-key"))
                .unwrap();
        }
    }

    fn reload(settings: &AiSettings) -> (AiSettings, String) {
        let mut layer = SettingsLayer::new(SETTINGS_SCHEMA_VERSION, BTreeMap::new()).unwrap();
        settings.write_to_settings_layer(&mut layer);
        let text = layer.serialize_toml().unwrap();
        (AiSettings::from_settings_layer(&layer), text)
    }

    #[test]
    fn a_new_profile_never_gets_an_old_key() {
        // The store may refuse every question: no answer of it is needed.
        let store = Stubborn(InMemoryCredentialStore::new());
        old_keys(&store);
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..200 {
            // Each round is a start with lost settings.
            let mut settings = AiSettings::default();
            for _ in 0..AI_MAX_PROFILES {
                settings.add_local_profile("Local LLM").unwrap();
            }
            assert!(settings.add_local_profile("Local LLM").is_err());
            for profile in &settings.profiles {
                validate_profile_id(&profile.id).unwrap();
                assert!(seen.insert(profile.id.clone()), "an id came twice");
                assert!(store.get_secret(&profile.id).unwrap().is_none());
                assert!(!profile.use_auth);
            }
            assert_eq!(settings.profiles[7].name, "Local LLM 8");
        }
    }

    #[test]
    fn a_profile_stays_when_its_key_cannot_be_deleted() {
        let store = Stubborn(InMemoryCredentialStore::new());
        let mut settings = AiSettings::default();
        settings.add_local_profile("Local LLM").unwrap();
        let id = settings.active_profile_id.clone().unwrap();
        store.set_secret(&id, &key("synthetic-key")).unwrap();
        let before = settings.clone();
        assert!(settings.remove_profile(&id, &store).is_err());
        assert_eq!(settings, before);
        // With a store that answers, both go, and a new profile starts without a key.
        settings.remove_profile(&id, &store.0).unwrap();
        assert!(settings.profiles.is_empty() && settings.active_profile_id.is_none());
        assert!(store.0.get_secret(&id).unwrap().is_none());
        settings.add_local_profile("Local LLM").unwrap();
        assert_ne!(settings.active_profile_id.as_deref(), Some(id.as_str()));
    }

    #[test]
    fn existing_profiles_keep_their_keys_and_lost_settings_hand_none_on() {
        let store = InMemoryCredentialStore::new();
        old_keys(&store);
        // Made by an earlier version.
        let mut settings = AiSettings::default();
        settings
            .add_profile(
                AiConnectionProfile::new("local-1", "Old", "http://127.0.0.1:1/v1", "m", true)
                    .unwrap(),
            )
            .unwrap();
        settings.active_profile_id = Some("local-1".to_owned());
        settings.add_local_profile("Local LLM").unwrap();
        let (after, text) = reload(&settings);
        assert_eq!(after, settings);
        assert!(store.get_secret("local-1").unwrap().is_some());
        assert!(!text.contains("synthetic-old-key"));

        // A damaged file that still names the active profile, but has lost the profile itself.
        settings.active_profile_id = Some("local-1".to_owned());
        let mut layer = SettingsLayer::new(SETTINGS_SCHEMA_VERSION, BTreeMap::new()).unwrap();
        settings.write_to_settings_layer(&mut layer);
        layer.entries_mut().remove("ai.profile_0.base_url");
        let damaged = AiSettings::from_settings_layer(&layer);
        assert_eq!(damaged.profiles.len(), 1);
        assert_eq!(damaged.active_profile_id, None);
    }

    /// Two profiles and an old key; what the server of the new profile receives.
    #[test]
    fn a_server_only_receives_the_key_of_its_own_profile() {
        let store = InMemoryCredentialStore::new();
        old_keys(&store);
        let server = MockHttpServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), |_req, mut s| {
            Box::pin(async move {
                let body = r#"{"data":[{"id":"m"}]}"#;
                let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n";
                let text = format!("{head}Content-Length: {}\r\n\r\n{body}", body.len());
                let _ = s.write_all(text.as_bytes()).await;
            })
        });
        let mut settings = AiSettings::default();
        settings.add_local_profile("Local LLM").unwrap();
        let profile = &mut settings.profiles[0];
        profile.base_url = validate_and_normalize_base_url(&server.base_url()).unwrap();
        // The user turns authentication on without having entered a key.
        profile.use_auth = true;
        let profile = profile.clone();
        let provider = OpenAiCompatProvider::new();
        let ask = || {
            let proc_rt = AiProcessRuntime::new_isolated_for_test();
            proc_rt.runtime().lock().unwrap().set_ai_enabled(true);
            let result = provider.fetch_models_managed(&proc_rt, &profile, &store);
            let sent = server.last_raw_request.lock().unwrap().take();
            (result, String::from_utf8(sent.unwrap_or_default()).unwrap())
        };
        let (_, sent) = ask();
        assert!(!sent.contains("synthetic-old-key"), "an old key was sent");
        assert!(!sent.to_ascii_lowercase().contains("authorization"));

        store
            .set_secret(&profile.id, &key("synthetic-own-key"))
            .unwrap();
        let (result, sent) = ask();
        result.unwrap();
        assert!(sent.contains("synthetic-own-key") && !sent.contains("synthetic-old-key"));
    }
}
