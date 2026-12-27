// SPDX-License-Identifier: Apache-2.0

//! Phase 8-5-2-R2: Process-shared 8 MiB bounded `AiRuntime` (`AiProcessRuntime::global()`, B-05 / R2-H02),
//! immutable structured approval snapshot & one-time owned `AiSendPermit` (B-01),
//! real owned capacity accounting & RAII worker leases (B-02),
//! single-concurrency generation-bound `/v1/models` with separated cache/in-flight reservations
//! (`ModelsFetchLease`, R2-H01 / R2-H03), and bounded tracked DNS workers (R2-H02).

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use momiji_storage::sha256::{Sha256, sha256_bytes};

use crate::ai_protocol::{
    AI_ERROR_BODY_MAX_READ_BYTES, AI_ERROR_SUMMARY_MAX_BYTES, AI_JSON_MAX_STRING_BYTES,
    AI_JSON_PARSE_WORK_BUDGET_BYTES, AI_MODELS_MAX_BODY_BYTES, AI_MODELS_MAX_OWNED_BYTES,
    AI_NON_STREAM_MAX_BODY_BYTES, AI_SSE_MAX_EVENT_BYTES, AI_SSE_MAX_LINE_BYTES,
    AI_SSE_RECV_CHUNK_BYTES, AI_SSE_UTF8_CARRY_RESERVE_BYTES,
};
use crate::ai_settings::{
    AI_MAX_INPUT_BYTES, AI_MAX_INSTRUCTION_BYTES, AI_MAX_MODEL_NAME_BYTES, AI_MAX_OUTPUT_BYTES,
    AI_MAX_SYSTEM_PROMPT_BYTES, AiConnectionProfile, AiScheme, AiTimeouts, NormalizedBaseUrl,
};

/// Process-wide direct-management budget for `AiRuntime`: strictly 8 MiB (8,388,608 B).
/// Completely isolated from `SyncRuntime` (16 MiB), `MountRuntime` (4 MiB), and diff engine (64 MiB).
pub const AI_RUNTIME_MAX_BUDGET_BYTES: usize = 8 * 1024 * 1024;
pub const AI_CONTAINER_BASE_BYTES: usize = 16 * 1024;

pub const AI_MAX_ACTIVE_PROCESS: usize = 2;
pub const AI_MAX_ACTIVE_PER_WINDOW: usize = 1;
pub const AI_MAX_QUEUED: usize = 4;
/// Total process-wide worker tracking cap across chat workers + DNS workers + models fetch (R2-H02).
pub const AI_MAX_FINISHING: usize = 8;
/// Maximum concurrent DNS helper workers within the process-wide cap of 8 (R2-H02).
pub const AI_MAX_DNS_WORKERS: usize = 2;
/// Maximum concurrent UI auxiliary workers (pre-send DNS prep & `/v1/models` wrappers, H-03 / V-01).
/// Counted inside the process-wide `AI_MAX_FINISHING = 8` worker cap, with headroom reserved
/// (`AI_MAX_DNS_WORKERS + 1 = 3`) so nested DNS / `/v1/models` acquisition can never deadlock.
pub const AI_MAX_AUX_WORKERS: usize = 2;
pub const AI_MAX_PENDING_APPROVALS: usize = 2;
pub const AI_MAX_PROPOSALS: usize = 8;
pub const AI_MAX_NOTIFICATIONS: usize = 16;

pub const AI_PROFILE_SNAPSHOT_RESERVE_BYTES: usize = 4 * 1024;
pub const AI_DNS_RESERVE_BYTES: usize = 512 + 2 * 1024;
pub const AI_DNS_WORKER_RESERVE_BYTES: usize = AI_DNS_RESERVE_BYTES;
/// Per-aux-worker pre-reserved tracking/metadata budget (H-03).
pub const AI_AUX_WORKER_RESERVE_BYTES: usize = 4 * 1024;
pub const AI_APPROVAL_HASH_WORK_RESERVE_BYTES: usize = 2 * 1024;
pub const AI_RESPONSE_HEADERS_RESERVE_BYTES: usize = 16 * 1024;
pub const AI_NOTIFY_SLOT_RESERVE_BYTES: usize = 4 * 1024;
pub const AI_ERROR_RESERVE_BYTES: usize = AI_ERROR_BODY_MAX_READ_BYTES + AI_ERROR_SUMMARY_MAX_BYTES;
pub const AI_CREDENTIAL_COEXIST_RESERVE_BYTES: usize = 5 * 1024;
pub const AI_DIFF_BUDGET_BYTES: usize = 512 * 1024;
pub const AI_PROPOSAL_META_RESERVE_BYTES: usize = 4 * 1024;

/// Exact peak reservation for one in-flight `/v1/models` fetch (R2-H03):
/// DNS (2,560) + profile (4,096) + credential/header (5,120) + HTTP resp headers (16,384)
/// + recv chunk (32,768) + fixed 256 KiB body buffer (262,144) + JSON parse work (131,072)
/// + deserialized new models owned cap (151,552) + error/notify (12,800) = 618,496 B (604 KiB).
///
/// Kept strictly separate from `models_cache_reserved_bytes` (<= 148 KiB) so old cache + in-flight
/// fetch coexistence (<= 752 KiB) is ALWAYS pre-reserved before any allocation (R2-H01 / R2-H03).
pub const AI_MODELS_INFLIGHT_RESERVE_BYTES: usize = AI_DNS_RESERVE_BYTES
    + AI_PROFILE_SNAPSHOT_RESERVE_BYTES
    + AI_CREDENTIAL_COEXIST_RESERVE_BYTES
    + AI_RESPONSE_HEADERS_RESERVE_BYTES
    + AI_SSE_RECV_CHUNK_BYTES
    + AI_MODELS_MAX_BODY_BYTES
    + AI_JSON_PARSE_WORK_BUDGET_BYTES
    + AI_MODELS_MAX_OWNED_BYTES
    + AI_ERROR_RESERVE_BYTES
    + AI_NOTIFY_SLOT_RESERVE_BYTES;

/// Maximum owned capacity for the cached `/v1/models` list (148 KiB, R2-H03).
pub const AI_MODELS_CACHE_MAX_BYTES: usize = AI_MODELS_MAX_OWNED_BYTES;

/// Fixed JSON syntax tokens constant for strict wire JSON upper bound (`phase-8-5-runtime.md` §2.1).
pub const AI_WIRE_JSON_FIXED_SYNTAX_BYTES: usize = 512;
pub const AI_MAX_ROLE_META_BYTES: usize = 256;

/// Non-streaming recv/parse/output coexistence reserve: 32 KiB + 256 KiB + 128 KiB + 128 KiB = 544 KiB.
pub const AI_NON_STREAM_RECV_RESERVE_BYTES: usize = AI_SSE_RECV_CHUNK_BYTES
    + AI_NON_STREAM_MAX_BODY_BYTES
    + AI_JSON_MAX_STRING_BYTES
    + AI_MAX_OUTPUT_BYTES;

/// SSE recv/parse/output coexistence reserve (excluding 4 KiB notify slot counted separately):
/// 32 KiB + 4 B + 64 KiB + 64 KiB + 128 KiB + 128 KiB = 425,988 B (416 KiB + 4 B).
pub const AI_SSE_RECV_RESERVE_WITHOUT_NOTIFY_BYTES: usize = AI_SSE_RECV_CHUNK_BYTES
    + AI_SSE_UTF8_CARRY_RESERVE_BYTES
    + AI_SSE_MAX_LINE_BYTES
    + AI_SSE_MAX_EVENT_BYTES
    + AI_JSON_MAX_STRING_BYTES
    + AI_MAX_OUTPUT_BYTES;

pub const AI_DNS_MAX_RAW_RECORDS: usize = 64;
pub const AI_DNS_MAX_UNIQUE_IPS: usize = 16;
pub const AI_DEFAULT_APPROVAL_TTL_SECS: u64 = 300;

/// Endpoint classification derived strictly from ALL verified DNS IPs (`phase-8-5-security.md` §2.3).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AiEndpointClass {
    Loopback,
    LanHttps,
    ExternalHttps,
}

impl AiEndpointClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Loopback => "loopback",
            Self::LanHttps => "lan_https",
            Self::ExternalHttps => "external_https",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AiDnsError {
    EmptyResolution,
    TooManyRawRecords { max: usize },
    TooManyUniqueIps { max: usize },
    HttpNonLoopbackDisallowed,
    PeerIpNotInVerifiedSet { peer: IpAddr },
    VerifiedIpsChangedAfterApproval,
    LookupFailed,
}

impl fmt::Display for AiDnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyResolution => write!(f, "DNS resolved zero IP addresses"),
            Self::TooManyRawRecords { max } => {
                write!(f, "DNS returned more than {max} raw records (rejected)")
            }
            Self::TooManyUniqueIps { max } => {
                write!(
                    f,
                    "DNS returned more than {max} unique IPs (rejected without truncation)"
                )
            }
            Self::HttpNonLoopbackDisallowed => {
                write!(
                    f,
                    "HTTP scheme is only allowed when ALL resolved IPs are real loopback"
                )
            }
            Self::PeerIpNotInVerifiedSet { peer } => {
                write!(
                    f,
                    "connected peer IP {peer} is not in approved verified_ips"
                )
            }
            Self::VerifiedIpsChangedAfterApproval => {
                write!(f, "resolved IPs changed after user approval")
            }
            Self::LookupFailed => write!(f, "DNS lookup failed"),
        }
    }
}

impl std::error::Error for AiDnsError {}

/// Normalizes IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to plain IPv4 BEFORE dedup/classification.
pub fn normalize_ip_addr(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
    }
}

fn is_real_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6 == Ipv6Addr::LOCALHOST,
    }
}

fn is_lan_or_non_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || (a == 100 && (64..=127).contains(&b))
                || v4 == Ipv4Addr::UNSPECIFIED
        }
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            v6.is_unspecified() || (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

/// Strictly validates and classifies DNS resolution results (`phase-8-5-security.md` §2.3).
pub fn verify_and_classify_dns_ips<I>(
    scheme: AiScheme,
    raw_ips: I,
) -> Result<(Vec<IpAddr>, AiEndpointClass), AiDnsError>
where
    I: IntoIterator<Item = IpAddr>,
{
    let mut raw_count = 0usize;
    let mut unique: Vec<IpAddr> = Vec::with_capacity(AI_DNS_MAX_UNIQUE_IPS);
    for raw_ip in raw_ips {
        raw_count += 1;
        if raw_count > AI_DNS_MAX_RAW_RECORDS {
            return Err(AiDnsError::TooManyRawRecords {
                max: AI_DNS_MAX_RAW_RECORDS,
            });
        }
        let norm = normalize_ip_addr(raw_ip);
        if !unique.contains(&norm) {
            if unique.len() >= AI_DNS_MAX_UNIQUE_IPS {
                return Err(AiDnsError::TooManyUniqueIps {
                    max: AI_DNS_MAX_UNIQUE_IPS,
                });
            }
            unique.push(norm);
        }
    }
    if unique.is_empty() {
        return Err(AiDnsError::EmptyResolution);
    }

    let mut all_loopback = true;
    let mut any_external = false;
    for &ip in &unique {
        if is_real_loopback(ip) {
            continue;
        }
        all_loopback = false;
        if !is_lan_or_non_public(ip) {
            any_external = true;
        }
    }

    let class = match scheme {
        AiScheme::Http => {
            if !all_loopback {
                return Err(AiDnsError::HttpNonLoopbackDisallowed);
            }
            AiEndpointClass::Loopback
        }
        AiScheme::Https => {
            if all_loopback {
                AiEndpointClass::Loopback
            } else if any_external {
                AiEndpointClass::ExternalHttps
            } else {
                AiEndpointClass::LanHttps
            }
        }
    };

    unique.shrink_to_fit();
    Ok((unique, class))
}

/// Returns true iff two verified IP slices represent the exact same set of normalized IPs (B-03).
pub fn verified_ip_sets_equal(approved: &[IpAddr], re_resolved: &[IpAddr]) -> bool {
    if approved.len() != re_resolved.len() {
        return false;
    }
    approved.iter().all(|ip| re_resolved.contains(ip))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AiChatMessage {
    pub role: String,
    pub content: String,
}

impl AiChatMessage {
    pub(crate) fn actual_owned_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.role.capacity())
            .saturating_add(self.content.capacity())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AiTargetBinding {
    pub doc_id: u64,
    pub view_id: u64,
    pub revision: u64,
    pub save_path_gen: u64,
    pub range_start: usize,
    pub range_end: usize,
    pub source_sha256: [u8; 32],
}

pub fn compute_wire_json_upper_bound(
    target_len: usize,
    instruction_len: usize,
    system_len: usize,
    model_len: usize,
    meta_str_len: usize,
) -> Option<usize> {
    let var_bytes = target_len
        .checked_add(instruction_len)?
        .checked_add(system_len)?
        .checked_add(model_len)?
        .checked_add(meta_str_len)?;
    var_bytes
        .checked_mul(6)?
        .checked_add(AI_WIRE_JSON_FIXED_SYNTAX_BYTES)
}

pub fn compute_pending_request_reserve_bytes(
    input_bytes: usize,
    wire_json_upper_bound: usize,
) -> Option<usize> {
    input_bytes
        .checked_add(AI_PROFILE_SNAPSHOT_RESERVE_BYTES)?
        .checked_add(AI_DNS_RESERVE_BYTES)?
        .checked_add(wire_json_upper_bound)?
        .checked_add(AI_APPROVAL_HASH_WORK_RESERVE_BYTES)
}

pub fn compute_active_execution_extra_reserve_bytes(stream: bool) -> Option<usize> {
    let recv_parse_out = if stream {
        AI_SSE_RECV_RESERVE_WITHOUT_NOTIFY_BYTES
    } else {
        AI_NON_STREAM_RECV_RESERVE_BYTES
    };
    AI_RESPONSE_HEADERS_RESERVE_BYTES
        .checked_add(recv_parse_out)?
        .checked_add(AI_NOTIFY_SLOT_RESERVE_BYTES)?
        .checked_add(AI_ERROR_RESERVE_BYTES)?
        .checked_add(AI_CREDENTIAL_COEXIST_RESERVE_BYTES)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AiApprovalState {
    Unapproved,
    Approved,
    Queued,
    PreSendReverifying,
    Consumed,
    Invalidated,
    Completed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AiInvalidationReason {
    AiDisabled,
    AiEnableGenerationMismatch,
    ProfileChanged,
    CredentialChanged,
    ModelOrUrlChanged,
    ApprovalExpired,
    RequestIdMismatch,
    AlreadyConsumed,
    Cancelled,
    Superseded,
    TargetBindingMismatch,
    VerifiedIpsMismatch,
    WireBodyDigestMismatch,
    InvalidState,
}

/// Immutable structured snapshot of an approved AI request (B-01).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AiApprovedRequestSnapshot {
    request_id: u64,
    window_id: u64,
    ai_enable_generation: u64,
    profile_id: String,
    profile_generation: u64,
    credential_generation: u64,
    http_method: &'static str,
    normalized_base_url: NormalizedBaseUrl,
    normalized_url: String,
    verified_ips: Vec<IpAddr>,
    endpoint_class: AiEndpointClass,
    use_auth: bool,
    timeouts: AiTimeouts,
    model: String,
    messages: Vec<AiChatMessage>,
    stream: bool,
    temperature_millis: Option<u32>,
    max_output_bytes: usize,
    wire_body_bytes: Vec<u8>,
    exact_body_sha256: [u8; 32],
    target_binding: AiTargetBinding,
    expires_at: Instant,
    snapshot_digest: [u8; 32],
}

impl AiApprovedRequestSnapshot {
    pub const fn request_id(&self) -> u64 {
        self.request_id
    }

    pub const fn window_id(&self) -> u64 {
        self.window_id
    }

    pub fn profile_id(&self) -> &str {
        &self.profile_id
    }

    pub fn normalized_base_url(&self) -> &NormalizedBaseUrl {
        &self.normalized_base_url
    }

    pub fn normalized_url(&self) -> &str {
        &self.normalized_url
    }

    pub fn verified_ips(&self) -> &[IpAddr] {
        &self.verified_ips
    }

    pub const fn endpoint_class(&self) -> AiEndpointClass {
        self.endpoint_class
    }

    pub const fn use_auth(&self) -> bool {
        self.use_auth
    }

    pub const fn timeouts(&self) -> AiTimeouts {
        self.timeouts
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn messages(&self) -> &[AiChatMessage] {
        &self.messages
    }

    pub const fn stream(&self) -> bool {
        self.stream
    }

    pub const fn max_output_bytes(&self) -> usize {
        self.max_output_bytes
    }

    pub const fn exact_body_sha256(&self) -> [u8; 32] {
        self.exact_body_sha256
    }

    pub const fn snapshot_digest(&self) -> [u8; 32] {
        self.snapshot_digest
    }

    pub fn target_binding(&self) -> &AiTargetBinding {
        &self.target_binding
    }

    pub fn actual_owned_bytes(&self) -> usize {
        let msgs_bytes: usize = self
            .messages
            .iter()
            .map(AiChatMessage::actual_owned_bytes)
            .sum::<usize>()
            .saturating_add(self.messages.capacity() * std::mem::size_of::<AiChatMessage>());
        std::mem::size_of::<Self>()
            .saturating_add(self.profile_id.capacity())
            .saturating_add(self.normalized_url.capacity())
            .saturating_add(self.normalized_base_url.canonical_base().len())
            .saturating_add(self.verified_ips.capacity() * std::mem::size_of::<IpAddr>())
            .saturating_add(self.model.capacity())
            .saturating_add(msgs_bytes)
            .saturating_add(self.wire_body_bytes.capacity())
    }

    pub fn compute_canonical_digest(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        hash_bytes_lp(&mut h, b"momiji-ai-snapshot-v2");
        h.update(&self.request_id.to_le_bytes());
        h.update(&self.window_id.to_le_bytes());
        h.update(&self.ai_enable_generation.to_le_bytes());
        hash_bytes_lp(&mut h, self.profile_id.as_bytes());
        h.update(&self.profile_generation.to_le_bytes());
        h.update(&self.credential_generation.to_le_bytes());
        hash_bytes_lp(&mut h, self.http_method.as_bytes());
        hash_bytes_lp(
            &mut h,
            self.normalized_base_url.scheme().as_str().as_bytes(),
        );
        hash_bytes_lp(&mut h, self.normalized_base_url.host().as_bytes());
        h.update(&self.normalized_base_url.port().to_le_bytes());
        hash_bytes_lp(&mut h, self.normalized_base_url.base_path().as_bytes());
        hash_bytes_lp(&mut h, self.normalized_url.as_bytes());
        h.update(&[u8::from(self.use_auth)]);
        h.update(&self.timeouts.connect_secs().to_le_bytes());
        h.update(&self.timeouts.first_byte_secs().to_le_bytes());
        h.update(&self.timeouts.idle_chunk_secs().to_le_bytes());
        h.update(&self.timeouts.total_secs().to_le_bytes());
        h.update(&(self.verified_ips.len() as u64).to_le_bytes());
        for ip in &self.verified_ips {
            match ip {
                IpAddr::V4(v4) => {
                    h.update(&[4]);
                    h.update(&v4.octets());
                }
                IpAddr::V6(v6) => {
                    h.update(&[6]);
                    h.update(&v6.octets());
                }
            }
        }
        hash_bytes_lp(&mut h, self.endpoint_class.as_str().as_bytes());
        hash_bytes_lp(&mut h, self.model.as_bytes());
        h.update(&(self.messages.len() as u64).to_le_bytes());
        for msg in &self.messages {
            hash_bytes_lp(&mut h, msg.role.as_bytes());
            hash_bytes_lp(&mut h, msg.content.as_bytes());
        }
        h.update(&[u8::from(self.stream)]);
        match self.temperature_millis {
            Some(t) => {
                h.update(&[1]);
                h.update(&t.to_le_bytes());
            }
            None => h.update(&[0]),
        }
        h.update(&(self.max_output_bytes as u64).to_le_bytes());
        h.update(&self.exact_body_sha256);
        h.update(&self.target_binding.doc_id.to_le_bytes());
        h.update(&self.target_binding.view_id.to_le_bytes());
        h.update(&self.target_binding.revision.to_le_bytes());
        h.update(&self.target_binding.save_path_gen.to_le_bytes());
        h.update(&(self.target_binding.range_start as u64).to_le_bytes());
        h.update(&(self.target_binding.range_end as u64).to_le_bytes());
        h.update(&self.target_binding.source_sha256);
        h.finalize()
    }
}

fn hash_bytes_lp(h: &mut Sha256, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

pub fn build_chat_completions_wire_json(
    model: &str,
    messages: &[AiChatMessage],
    stream: bool,
    temperature_millis: Option<u32>,
    max_tokens: Option<u32>,
) -> Result<Vec<u8>, AiRuntimeError> {
    #[derive(serde::Serialize)]
    struct WireMsg<'a> {
        role: &'a str,
        content: &'a str,
    }
    #[derive(serde::Serialize)]
    struct WireBody<'a> {
        model: &'a str,
        messages: Vec<WireMsg<'a>>,
        stream: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        temperature: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_tokens: Option<u32>,
    }

    let wire_msgs: Vec<WireMsg<'_>> = messages
        .iter()
        .map(|m| WireMsg {
            role: &m.role,
            content: &m.content,
        })
        .collect();
    let body = WireBody {
        model,
        messages: wire_msgs,
        stream,
        temperature: temperature_millis.map(|m| f64::from(m) / 1000.0),
        max_tokens,
    };
    let mut bytes = serde_json::to_vec(&body).map_err(|_| AiRuntimeError::SerializationFailed)?;
    bytes.shrink_to_fit();
    Ok(bytes)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AiLiveVerificationContext {
    pub ai_enabled: bool,
    pub ai_enable_generation: u64,
    pub profile_id: String,
    pub profile_generation: u64,
    pub credential_generation: u64,
    pub model: String,
    pub normalized_url: String,
    pub target_binding: AiTargetBinding,
}

#[derive(Clone, Debug)]
pub struct AiPreSendPrep {
    pub(crate) request_id: u64,
    pub(crate) profile_id: String,
    pub(crate) normalized_base_url: NormalizedBaseUrl,
    pub(crate) verified_ips: Vec<IpAddr>,
    pub(crate) endpoint_class: AiEndpointClass,
    pub(crate) use_auth: bool,
    pub(crate) timeouts: AiTimeouts,
}

#[derive(Debug)]
pub struct AiSendPermit {
    request_id: u64,
    peer_ip: IpAddr,
    normalized_base_url: NormalizedBaseUrl,
    wire_body_bytes: Vec<u8>,
    stream: bool,
    max_output_bytes: usize,
    use_auth: bool,
}

impl AiSendPermit {
    pub const fn request_id(&self) -> u64 {
        self.request_id
    }

    pub const fn peer_ip(&self) -> IpAddr {
        self.peer_ip
    }

    pub(crate) fn into_wire_parts(self) -> (NormalizedBaseUrl, Vec<u8>, bool, usize, bool, IpAddr) {
        (
            self.normalized_base_url,
            self.wire_body_bytes,
            self.stream,
            self.max_output_bytes,
            self.use_auth,
            self.peer_ip,
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelsApplyOutcome {
    Applied,
    StaleDiscarded,
    FailedCleared,
    BudgetRejected,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AiRuntimeError {
    AiDisabled,
    ShuttingDown,
    InputTooLarge { actual: usize, max: usize },
    BudgetOverflow,
    BudgetExceeded { needed: usize, available: usize },
    PendingCapacityFull { max: usize },
    QueueCapacityFull { max: usize },
    ActiveCapacityFull,
    FinishingCapacityFull { max: usize },
    DuplicateWorker,
    ModelsFetchBusy,
    DnsWorkerBusy { max: usize },
    AuxWorkerBusy { max: usize },
    WorkerSpawnFailed,
    NotFound,
    InvalidState,
    Invalidated(AiInvalidationReason),
    SerializationFailed,
    WireBodyExceedsUpperBound { actual: usize, upper_bound: usize },
}

impl fmt::Display for AiRuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AiDisabled => write!(f, "AI feature is disabled"),
            Self::ShuttingDown => write!(f, "AI runtime is shutting down"),
            Self::InputTooLarge { actual, max } => {
                write!(f, "AI input {actual} bytes exceeds maximum {max} bytes")
            }
            Self::BudgetOverflow => write!(f, "AI runtime capacity calculation overflowed"),
            Self::BudgetExceeded { needed, available } => {
                write!(
                    f,
                    "AI runtime 8 MiB budget exceeded (needed {needed} B, available {available} B)"
                )
            }
            Self::PendingCapacityFull { max } => {
                write!(f, "AI pending approval slots full (max {max})")
            }
            Self::QueueCapacityFull { max } => write!(f, "AI request queue full (max {max})"),
            Self::ActiveCapacityFull => write!(f, "AI active concurrency limit reached"),
            Self::FinishingCapacityFull { max } => {
                write!(f, "AI finishing slots full (max {max})")
            }
            Self::DuplicateWorker => write!(f, "worker already tracked for this request_id"),
            Self::ModelsFetchBusy => {
                write!(f, "another /v1/models fetch is still running")
            }
            Self::DnsWorkerBusy { max } => {
                write!(f, "DNS worker limit reached (max {max})")
            }
            Self::AuxWorkerBusy { max } => {
                write!(f, "AI auxiliary worker limit reached (max {max})")
            }
            Self::WorkerSpawnFailed => write!(f, "failed to spawn background worker thread"),
            Self::NotFound => write!(f, "AI request not found"),
            Self::InvalidState => write!(f, "AI request is in an invalid state"),
            Self::Invalidated(reason) => write!(f, "AI request invalidated: {reason:?}"),
            Self::SerializationFailed => write!(f, "AI request JSON serialization failed"),
            Self::WireBodyExceedsUpperBound {
                actual,
                upper_bound,
            } => write!(
                f,
                "serialized wire body {actual} B exceeded reserved upper bound {upper_bound} B"
            ),
        }
    }
}

impl std::error::Error for AiRuntimeError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AiProposalEntry {
    pub proposal_id: u64,
    pub request_id: u64,
    pub doc_id: u64,
    pub view_id: u64,
    pub profile_generation: u64,
    pub ai_enable_generation: u64,
    pub source_text: String,
    pub proposed_text: String,
    pub diff_complete: bool,
    pub reserved_bytes: usize,
}

impl AiProposalEntry {
    pub fn actual_owned_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.source_text.capacity())
            .saturating_add(self.proposed_text.capacity())
    }
}

#[derive(Clone, Debug)]
struct ManagedRequest {
    snapshot: AiApprovedRequestSnapshot,
    state: AiApprovalState,
    consumed: bool,
    cancelled: bool,
    superseded: bool,
    cancel_flag: Arc<AtomicBool>,
    reserved_bytes: usize,
    enqueued_at: Option<Instant>,
}

/// Active in-flight `/v1/models` slot (strictly max 1 process-wide, R2-H01).
/// Its `reserved_bytes` is completely separate from `models_cache_reserved_bytes` and is NEVER
/// released by cancellation, AI OFF, or cache clearing until the owning `ModelsFetchLease` finishes/drops.
#[derive(Debug)]
struct ModelsInflightSlot {
    models_generation: u64,
    cancel_flag: Arc<AtomicBool>,
    reserved_bytes: usize,
}

pub struct AiPrepareRequestSpec<'a> {
    pub window_id: u64,
    pub profile: &'a AiConnectionProfile,
    pub verified_ips: &'a [IpAddr],
    pub endpoint_class: AiEndpointClass,
    pub system_prompt: &'a str,
    pub user_instruction: &'a str,
    pub target_text: &'a str,
    pub temperature_millis: Option<u32>,
    pub max_tokens: Option<u32>,
    pub target_binding: &'a AiTargetBinding,
    pub approval_ttl: Duration,
}

fn models_actual_owned_bytes(models: &[String], vec_cap: usize) -> usize {
    let elem_bytes: usize = models.iter().map(String::capacity).sum();
    elem_bytes.saturating_add(vec_cap.saturating_mul(std::mem::size_of::<String>()))
}

/// Process-wide bounded `AiRuntime`.
pub struct AiRuntime {
    ai_enabled: bool,
    ai_enable_generation: u64,
    profile_generation: u64,
    credential_generation: u64,
    models_generation: u64,
    models_inflight: Option<ModelsInflightSlot>,
    models_cached_profile_id: Option<String>,
    next_request_id: u64,
    next_proposal_id: u64,
    reserved_bytes: usize,
    peak_reserved_bytes: usize,
    pending: Vec<ManagedRequest>,
    queued: Vec<ManagedRequest>,
    active: Vec<ManagedRequest>,
    finishing: Vec<ManagedRequest>,
    proposals: Vec<AiProposalEntry>,
    cached_models: AiBudgetedModels,
    /// Lock-free accumulator for `AiBudgetedModels` dropped while `AiRuntime` lock is held or
    /// asynchronously from GUI/render snapshots (V-03). Never deadlocks and stays exact.
    deferred_models_release: Arc<AtomicUsize>,
    /// Reserved bytes ONLY for `cached_models` (including any live shared GUI snapshots, V-03).
    models_cache_reserved_bytes: usize,
    /// Reserved bytes ONLY for currently live DNS helper workers (R2-H02).
    dns_workers_reserved_bytes: usize,
    /// Reserved bytes ONLY for currently live UI auxiliary workers (H-03).
    aux_workers_reserved_bytes: usize,
    /// Reserved bytes for AI UI-owned buffers leased via RAII `AiBudgetLease` (H-01 / H-02).
    ui_reserved_bytes: usize,
    active_diff_reserved_bytes: usize,
    #[cfg(any(test, feature = "gui-test"))]
    owned_alloc_events: usize,
}

impl AiRuntime {
    pub(crate) fn new() -> Self {
        Self {
            ai_enabled: false,
            ai_enable_generation: 0,
            profile_generation: 0,
            credential_generation: 0,
            models_generation: 0,
            models_inflight: None,
            models_cached_profile_id: None,
            next_request_id: 1,
            next_proposal_id: 1,
            reserved_bytes: AI_CONTAINER_BASE_BYTES,
            peak_reserved_bytes: AI_CONTAINER_BASE_BYTES,
            pending: Vec::with_capacity(AI_MAX_PENDING_APPROVALS),
            queued: Vec::with_capacity(AI_MAX_QUEUED),
            active: Vec::with_capacity(AI_MAX_ACTIVE_PROCESS),
            finishing: Vec::with_capacity(AI_MAX_FINISHING),
            proposals: Vec::with_capacity(AI_MAX_PROPOSALS + 1),
            cached_models: AiBudgetedModels::empty(),
            deferred_models_release: Arc::new(AtomicUsize::new(0)),
            models_cache_reserved_bytes: 0,
            dns_workers_reserved_bytes: 0,
            aux_workers_reserved_bytes: 0,
            ui_reserved_bytes: 0,
            active_diff_reserved_bytes: 0,
            #[cfg(any(test, feature = "gui-test"))]
            owned_alloc_events: 0,
        }
    }

    pub const fn ai_enabled(&self) -> bool {
        self.ai_enabled
    }

    pub const fn ai_enable_generation(&self) -> u64 {
        self.ai_enable_generation
    }

    pub const fn profile_generation(&self) -> u64 {
        self.profile_generation
    }

    pub const fn credential_generation(&self) -> u64 {
        self.credential_generation
    }

    pub const fn models_generation(&self) -> u64 {
        self.models_generation
    }

    pub fn reserved_bytes(&self) -> usize {
        let pending_rel = self
            .deferred_models_release
            .load(Ordering::SeqCst)
            .min(self.models_cache_reserved_bytes);
        self.reserved_bytes
            .saturating_sub(pending_rel)
            .max(AI_CONTAINER_BASE_BYTES)
    }

    pub fn dynamic_reserved_bytes(&self) -> usize {
        self.reserved_bytes()
            .saturating_sub(AI_CONTAINER_BASE_BYTES)
    }

    pub const fn peak_reserved_bytes(&self) -> usize {
        self.peak_reserved_bytes
    }

    pub fn available_budget_bytes(&self) -> usize {
        AI_RUNTIME_MAX_BUDGET_BYTES.saturating_sub(self.reserved_bytes())
    }

    pub fn models_cache_reserved_bytes(&self) -> usize {
        let pending_rel = self.deferred_models_release.load(Ordering::SeqCst);
        self.models_cache_reserved_bytes.saturating_sub(pending_rel)
    }

    pub fn models_inflight_reserved_bytes(&self) -> usize {
        self.models_inflight
            .as_ref()
            .map_or(0, |s| s.reserved_bytes)
    }

    pub fn is_models_fetch_inflight(&self) -> bool {
        self.models_inflight.is_some()
    }

    pub const fn dns_workers_reserved_bytes(&self) -> usize {
        self.dns_workers_reserved_bytes
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn queued_count(&self) -> usize {
        self.queued.len()
    }

    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    pub fn finishing_count(&self) -> usize {
        self.finishing.len()
    }

    pub fn proposals_count(&self) -> usize {
        self.proposals.len()
    }

    pub fn cached_models(&self) -> &[String] {
        self.cached_models.as_slice()
    }

    /// Returns a budget-bound shared handle to the cached model list (V-03).
    /// While any clone of `AiBudgetedModels` remains alive, its cache budget reservation
    /// stays active in `AiRuntime`—even after `clear_cached_models()` or cache replacement.
    pub fn cached_models_shared(&self) -> AiBudgetedModels {
        self.cached_models.clone()
    }

    fn flush_deferred_models_releases(&mut self) {
        let released = self.deferred_models_release.swap(0, Ordering::SeqCst);
        if released > 0 {
            let actual = released.min(self.models_cache_reserved_bytes);
            self.models_cache_reserved_bytes -= actual;
            self.release_bytes(actual);
        }
    }

    pub const fn ui_reserved_bytes(&self) -> usize {
        self.ui_reserved_bytes
    }

    pub const fn aux_workers_reserved_bytes(&self) -> usize {
        self.aux_workers_reserved_bytes
    }

    pub fn cached_models_profile_id(&self) -> Option<&str> {
        self.models_cached_profile_id.as_deref()
    }

    pub fn has_active_request(&self, request_id: u64) -> bool {
        self.active
            .iter()
            .any(|r| r.snapshot.request_id == request_id)
    }

    pub fn active_request_view_id(&self, request_id: u64) -> Option<u64> {
        self.active
            .iter()
            .find(|r| r.snapshot.request_id == request_id)
            .map(|r| r.snapshot.target_binding.view_id)
    }

    #[cfg(any(test, feature = "gui-test"))]
    pub const fn owned_alloc_events(&self) -> usize {
        self.owned_alloc_events
    }

    pub fn can_admit_bytes(&self, add_bytes: usize) -> Result<usize, AiRuntimeError> {
        let total = self
            .reserved_bytes()
            .checked_add(add_bytes)
            .ok_or(AiRuntimeError::BudgetOverflow)?;
        if total > AI_RUNTIME_MAX_BUDGET_BYTES {
            return Err(AiRuntimeError::BudgetExceeded {
                needed: add_bytes,
                available: self.available_budget_bytes(),
            });
        }
        Ok(total)
    }

    fn charge_bytes(&mut self, add_bytes: usize) -> Result<(), AiRuntimeError> {
        self.flush_deferred_models_releases();
        // Always compute against raw `self.reserved_bytes` (never the virtual `self.reserved_bytes()`
        // which subtracts un-flushed `deferred_models_release`), preventing any double-release
        // if a concurrent `AiBudgetedModels` drops between flush and write-back (R2 internal review).
        let next = match self.reserved_bytes.checked_add(add_bytes) {
            Some(v) if v <= AI_RUNTIME_MAX_BUDGET_BYTES => v,
            Some(_) => {
                self.flush_deferred_models_releases();
                let v2 = self
                    .reserved_bytes
                    .checked_add(add_bytes)
                    .ok_or(AiRuntimeError::BudgetOverflow)?;
                if v2 > AI_RUNTIME_MAX_BUDGET_BYTES {
                    return Err(AiRuntimeError::BudgetExceeded {
                        needed: add_bytes,
                        available: AI_RUNTIME_MAX_BUDGET_BYTES.saturating_sub(self.reserved_bytes),
                    });
                }
                v2
            }
            None => return Err(AiRuntimeError::BudgetOverflow),
        };
        self.reserved_bytes = next;
        if self.reserved_bytes > self.peak_reserved_bytes {
            self.peak_reserved_bytes = self.reserved_bytes;
        }
        Ok(())
    }

    fn release_bytes(&mut self, sub_bytes: usize) {
        self.reserved_bytes = self
            .reserved_bytes
            .saturating_sub(sub_bytes)
            .max(AI_CONTAINER_BASE_BYTES);
    }

    pub(crate) fn reserve_dns_worker_bytes(&mut self) -> Result<(), AiRuntimeError> {
        if !self.ai_enabled {
            return Err(AiRuntimeError::AiDisabled);
        }
        self.charge_bytes(AI_DNS_WORKER_RESERVE_BYTES)?;
        self.dns_workers_reserved_bytes = self
            .dns_workers_reserved_bytes
            .saturating_add(AI_DNS_WORKER_RESERVE_BYTES);
        Ok(())
    }

    pub(crate) fn release_dns_worker_bytes(&mut self) {
        if self.dns_workers_reserved_bytes >= AI_DNS_WORKER_RESERVE_BYTES {
            self.dns_workers_reserved_bytes -= AI_DNS_WORKER_RESERVE_BYTES;
            self.release_bytes(AI_DNS_WORKER_RESERVE_BYTES);
        }
    }

    pub(crate) fn reserve_aux_worker_bytes(&mut self) -> Result<(), AiRuntimeError> {
        if !self.ai_enabled {
            return Err(AiRuntimeError::AiDisabled);
        }
        self.charge_bytes(AI_AUX_WORKER_RESERVE_BYTES)?;
        self.aux_workers_reserved_bytes = self
            .aux_workers_reserved_bytes
            .saturating_add(AI_AUX_WORKER_RESERVE_BYTES);
        Ok(())
    }

    pub(crate) fn release_aux_worker_bytes(&mut self) {
        if self.aux_workers_reserved_bytes >= AI_AUX_WORKER_RESERVE_BYTES {
            self.aux_workers_reserved_bytes -= AI_AUX_WORKER_RESERVE_BYTES;
            self.release_bytes(AI_AUX_WORKER_RESERVE_BYTES);
        }
    }

    /// Pre-reserves `bytes` from the shared 8 MiB AI budget for AI UI-owned buffers (H-01 / H-02).
    /// Fails closed if AI is disabled, arithmetic overflows, or the 8 MiB budget would be exceeded.
    pub fn reserve_ui_bytes(&mut self, bytes: usize) -> Result<(), AiRuntimeError> {
        if !self.ai_enabled {
            return Err(AiRuntimeError::AiDisabled);
        }
        if bytes == 0 {
            return Ok(());
        }
        self.charge_bytes(bytes)?;
        self.ui_reserved_bytes = self.ui_reserved_bytes.saturating_add(bytes);
        Ok(())
    }

    /// Releases previously reserved UI-owned bytes back to the shared 8 MiB AI budget.
    pub fn release_ui_bytes(&mut self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let actual = bytes.min(self.ui_reserved_bytes);
        self.ui_reserved_bytes -= actual;
        self.release_bytes(actual);
    }

    /// Toggles AI ON/OFF. Switching OFF increments `ai_enable_generation` and `models_generation`,
    /// cancels all active/queued/pending requests and signals any in-flight `/v1/models` fetch,
    /// clears proposals and cached models—while strictly PRESERVING reservations of still-running
    /// chat/models/DNS workers until their real exit and buffer drop (R2-H01 / R2-H02).
    pub fn set_ai_enabled(&mut self, enabled: bool) {
        if self.ai_enabled == enabled {
            return;
        }
        self.ai_enabled = enabled;
        self.ai_enable_generation = self.ai_enable_generation.wrapping_add(1);
        if !enabled {
            self.invalidate_all_non_active_and_cancel_active();
            self.clear_proposals();
            self.cancel_models_inflight_and_clear_cache();
        }
    }

    pub fn bump_profile_generation(&mut self) {
        self.profile_generation = self.profile_generation.wrapping_add(1);
        self.invalidate_all_non_active_and_cancel_active();
        self.clear_proposals();
        self.cancel_models_inflight_and_clear_cache();
    }

    pub fn bump_credential_generation(&mut self) {
        self.credential_generation = self.credential_generation.wrapping_add(1);
        self.invalidate_all_non_active_and_cancel_active();
        self.cancel_models_inflight_and_clear_cache();
    }

    pub fn invalidate_for_document_change(&mut self, doc_id: u64) {
        self.invalidate_matching(|r| r.snapshot.target_binding.doc_id == doc_id);
    }

    pub fn invalidate_for_tab_close(&mut self, view_id: u64) {
        self.invalidate_matching(|r| r.snapshot.target_binding.view_id == view_id);
        let mut freed = 0usize;
        self.proposals.retain(|p| {
            if p.view_id == view_id {
                freed = freed.saturating_add(p.reserved_bytes);
                false
            } else {
                true
            }
        });
        self.release_bytes(freed);
    }

    /// Signals cancellation on any in-flight `/v1/models` fetch and clears ONLY the cached list.
    /// NEVER releases `models_inflight.reserved_bytes` before real worker exit (R2-H01).
    pub fn cancel_models_inflight_and_clear_cache(&mut self) {
        self.models_generation = self.models_generation.wrapping_add(1);
        if let Some(ref slot) = self.models_inflight {
            slot.cancel_flag.store(true, Ordering::SeqCst);
        }
        self.clear_cached_models();
    }

    /// Clears ONLY the cached `/v1/models` slot (V-03).
    /// The old cache's `ModelsCacheLease` is released ONLY when the last `AiBudgetedModels`
    /// owner (including any GUI/render snapshot) drops—never prematurely while data is still live.
    /// NEVER touches `models_inflight` or its reservation (R2-H01).
    pub fn clear_cached_models(&mut self) {
        let old = std::mem::replace(&mut self.cached_models, AiBudgetedModels::empty());
        self.models_cached_profile_id = None;
        drop(old);
        self.flush_deferred_models_releases();
    }

    fn invalidate_all_non_active_and_cancel_active(&mut self) {
        self.invalidate_matching(|_| true);
    }

    fn invalidate_matching<F>(&mut self, predicate: F)
    where
        F: Fn(&ManagedRequest) -> bool,
    {
        let mut freed = 0usize;
        self.pending.retain(|r| {
            if predicate(r) {
                r.cancel_flag.store(true, Ordering::SeqCst);
                freed = freed.saturating_add(r.reserved_bytes);
                false
            } else {
                true
            }
        });
        self.queued.retain(|r| {
            if predicate(r) {
                r.cancel_flag.store(true, Ordering::SeqCst);
                freed = freed.saturating_add(r.reserved_bytes);
                false
            } else {
                true
            }
        });
        self.release_bytes(freed);

        for r in &mut self.active {
            if predicate(r) {
                r.superseded = true;
                r.cancelled = true;
                r.cancel_flag.store(true, Ordering::SeqCst);
                if !r.consumed {
                    r.state = AiApprovalState::Invalidated;
                }
            }
        }
    }

    pub fn prepare_pending_approval(
        &mut self,
        spec: AiPrepareRequestSpec<'_>,
        now: Instant,
    ) -> Result<u64, AiRuntimeError> {
        if !self.ai_enabled {
            return Err(AiRuntimeError::AiDisabled);
        }
        if self.pending.len() >= AI_MAX_PENDING_APPROVALS {
            return Err(AiRuntimeError::PendingCapacityFull {
                max: AI_MAX_PENDING_APPROVALS,
            });
        }
        let max_input = spec.profile.max_input_bytes.min(AI_MAX_INPUT_BYTES);
        if spec.target_text.len() > max_input {
            return Err(AiRuntimeError::InputTooLarge {
                actual: spec.target_text.len(),
                max: max_input,
            });
        }
        if spec.user_instruction.len() > AI_MAX_INSTRUCTION_BYTES {
            return Err(AiRuntimeError::InputTooLarge {
                actual: spec.user_instruction.len(),
                max: AI_MAX_INSTRUCTION_BYTES,
            });
        }
        if spec.system_prompt.len() > AI_MAX_SYSTEM_PROMPT_BYTES {
            return Err(AiRuntimeError::InputTooLarge {
                actual: spec.system_prompt.len(),
                max: AI_MAX_SYSTEM_PROMPT_BYTES,
            });
        }
        if spec.profile.model.len() > AI_MAX_MODEL_NAME_BYTES {
            return Err(AiRuntimeError::InputTooLarge {
                actual: spec.profile.model.len(),
                max: AI_MAX_MODEL_NAME_BYTES,
            });
        }
        if spec.verified_ips.is_empty() || spec.verified_ips.len() > AI_DNS_MAX_UNIQUE_IPS {
            return Err(AiRuntimeError::InvalidState);
        }

        let meta_str_len = "system".len() + "user".len();
        let input_bytes = spec
            .target_text
            .len()
            .checked_add(spec.user_instruction.len())
            .and_then(|v| v.checked_add(spec.system_prompt.len()))
            .and_then(|v| v.checked_add(spec.profile.model.len()))
            .and_then(|v| v.checked_add(meta_str_len))
            .ok_or(AiRuntimeError::BudgetOverflow)?;
        let wire_upper = compute_wire_json_upper_bound(
            spec.target_text.len(),
            spec.user_instruction.len(),
            spec.system_prompt.len(),
            spec.profile.model.len(),
            meta_str_len,
        )
        .ok_or(AiRuntimeError::BudgetOverflow)?;
        let reserve_bytes = compute_pending_request_reserve_bytes(input_bytes, wire_upper)
            .ok_or(AiRuntimeError::BudgetOverflow)?;

        self.can_admit_bytes(reserve_bytes)?;

        #[cfg(any(test, feature = "gui-test"))]
        {
            self.owned_alloc_events += 1;
        }

        let mut messages = Vec::with_capacity(2);
        if !spec.system_prompt.is_empty() {
            let mut s = spec.system_prompt.to_owned();
            s.shrink_to_fit();
            messages.push(AiChatMessage {
                role: "system".to_owned(),
                content: s,
            });
        }
        let mut user_content = if spec.user_instruction.is_empty() {
            spec.target_text.to_owned()
        } else if spec.target_text.is_empty() {
            spec.user_instruction.to_owned()
        } else {
            format!(
                "{}\n\n<document_data>\n{}\n</document_data>",
                spec.user_instruction, spec.target_text
            )
        };
        user_content.shrink_to_fit();
        messages.push(AiChatMessage {
            role: "user".to_owned(),
            content: user_content,
        });
        messages.shrink_to_fit();

        let wire_body_bytes = build_chat_completions_wire_json(
            &spec.profile.model,
            &messages,
            spec.profile.stream,
            spec.temperature_millis,
            spec.max_tokens,
        )?;
        if wire_body_bytes.len() > wire_upper {
            return Err(AiRuntimeError::WireBodyExceedsUpperBound {
                actual: wire_body_bytes.len(),
                upper_bound: wire_upper,
            });
        }
        let exact_body_sha256 = sha256_bytes(&wire_body_bytes);

        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);

        let mut verified_ips = spec.verified_ips.to_vec();
        verified_ips.shrink_to_fit();

        let mut snapshot = AiApprovedRequestSnapshot {
            request_id,
            window_id: spec.window_id,
            ai_enable_generation: self.ai_enable_generation,
            profile_id: spec.profile.id.clone(),
            profile_generation: self.profile_generation,
            credential_generation: self.credential_generation,
            http_method: "POST",
            normalized_base_url: spec.profile.base_url.clone(),
            normalized_url: spec.profile.base_url.chat_completions_url(),
            verified_ips,
            endpoint_class: spec.endpoint_class,
            use_auth: spec.profile.use_auth,
            timeouts: spec.profile.timeouts,
            model: spec.profile.model.clone(),
            messages,
            stream: spec.profile.stream,
            temperature_millis: spec.temperature_millis,
            max_output_bytes: spec.profile.max_output_bytes.min(AI_MAX_OUTPUT_BYTES),
            wire_body_bytes,
            exact_body_sha256,
            target_binding: spec.target_binding.clone(),
            expires_at: now + spec.approval_ttl,
            snapshot_digest: [0u8; 32],
        };
        snapshot.snapshot_digest = snapshot.compute_canonical_digest();

        let final_reserve = reserve_bytes.max(snapshot.actual_owned_bytes());
        self.charge_bytes(final_reserve)?;
        self.pending.push(ManagedRequest {
            snapshot,
            state: AiApprovalState::Unapproved,
            consumed: false,
            cancelled: false,
            superseded: false,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            reserved_bytes: final_reserve,
            enqueued_at: None,
        });

        Ok(request_id)
    }

    pub fn pending_snapshot(&self, request_id: u64) -> Option<&AiApprovedRequestSnapshot> {
        self.pending
            .iter()
            .find(|r| r.snapshot.request_id == request_id)
            .map(|r| &r.snapshot)
    }

    pub fn approve_and_enqueue(
        &mut self,
        request_id: u64,
        expected_snapshot_digest: [u8; 32],
        now: Instant,
    ) -> Result<(), AiRuntimeError> {
        if !self.ai_enabled {
            return Err(AiRuntimeError::AiDisabled);
        }
        if self.queued.len() >= AI_MAX_QUEUED {
            return Err(AiRuntimeError::QueueCapacityFull { max: AI_MAX_QUEUED });
        }
        let Some(pos) = self
            .pending
            .iter()
            .position(|r| r.snapshot.request_id == request_id)
        else {
            return Err(AiRuntimeError::NotFound);
        };
        let req = &self.pending[pos];
        if req.state != AiApprovalState::Unapproved
            || req.snapshot.snapshot_digest != expected_snapshot_digest
        {
            return Err(AiRuntimeError::InvalidState);
        }
        if now > req.snapshot.expires_at {
            let removed = self.pending.remove(pos);
            self.release_bytes(removed.reserved_bytes);
            return Err(AiRuntimeError::Invalidated(
                AiInvalidationReason::ApprovalExpired,
            ));
        }

        let mut req = self.pending.remove(pos);
        req.state = AiApprovalState::Approved;
        req.state = AiApprovalState::Queued;
        req.enqueued_at = Some(now);
        self.queued.push(req);
        Ok(())
    }

    pub fn start_next_queued(
        &mut self,
        now: Instant,
    ) -> Result<Option<(u64, Arc<AtomicBool>)>, AiRuntimeError> {
        if !self.ai_enabled {
            return Ok(None);
        }
        let mut freed_expired = 0usize;
        self.queued.retain(|r| {
            let expired = now > r.snapshot.expires_at
                || r.enqueued_at.is_some_and(|t| {
                    now.saturating_duration_since(t)
                        > Duration::from_secs(crate::ai_settings::AI_QUEUE_TIMEOUT_FIXED_SECS)
                });
            if expired {
                r.cancel_flag.store(true, Ordering::SeqCst);
                freed_expired = freed_expired.saturating_add(r.reserved_bytes);
                false
            } else {
                true
            }
        });
        self.release_bytes(freed_expired);

        if self.active.len() >= AI_MAX_ACTIVE_PROCESS {
            return Ok(None);
        }
        if self.active.len() + self.finishing.len() >= AI_MAX_FINISHING {
            return Err(AiRuntimeError::FinishingCapacityFull {
                max: AI_MAX_FINISHING,
            });
        }

        let Some(pos) = self.queued.iter().position(|q| {
            let win_active = self
                .active
                .iter()
                .filter(|a| a.snapshot.window_id == q.snapshot.window_id)
                .count();
            win_active < AI_MAX_ACTIVE_PER_WINDOW
        }) else {
            return Ok(None);
        };

        let extra_reserve =
            compute_active_execution_extra_reserve_bytes(self.queued[pos].snapshot.stream)
                .ok_or(AiRuntimeError::BudgetOverflow)?;
        self.can_admit_bytes(extra_reserve)?;

        let mut req = self.queued.remove(pos);
        self.charge_bytes(extra_reserve)?;
        req.reserved_bytes = req
            .reserved_bytes
            .checked_add(extra_reserve)
            .ok_or(AiRuntimeError::BudgetOverflow)?;
        req.state = AiApprovalState::PreSendReverifying;
        let req_id = req.snapshot.request_id;
        let cancel_flag = Arc::clone(&req.cancel_flag);
        self.active.push(req);
        Ok(Some((req_id, cancel_flag)))
    }

    pub fn initial_pre_send_reverify(
        &mut self,
        request_id: u64,
        live: &AiLiveVerificationContext,
        now: Instant,
    ) -> Result<AiPreSendPrep, AiInvalidationReason> {
        let Some(req) = self
            .active
            .iter_mut()
            .find(|r| r.snapshot.request_id == request_id)
        else {
            return Err(AiInvalidationReason::RequestIdMismatch);
        };
        if let Err(reason) = verify_11_invariants(req, live, None, now) {
            req.state = AiApprovalState::Invalidated;
            req.cancel_flag.store(true, Ordering::SeqCst);
            return Err(reason);
        }
        Ok(AiPreSendPrep {
            request_id: req.snapshot.request_id,
            profile_id: req.snapshot.profile_id.clone(),
            normalized_base_url: req.snapshot.normalized_base_url.clone(),
            verified_ips: req.snapshot.verified_ips.clone(),
            endpoint_class: req.snapshot.endpoint_class,
            use_auth: req.snapshot.use_auth,
            timeouts: req.snapshot.timeouts,
        })
    }

    pub fn try_atomic_consume_for_send(
        &mut self,
        request_id: u64,
        live: &AiLiveVerificationContext,
        connected_peer_ip: IpAddr,
        now: Instant,
    ) -> Result<AiSendPermit, AiInvalidationReason> {
        let Some(req) = self
            .active
            .iter_mut()
            .find(|r| r.snapshot.request_id == request_id)
        else {
            return Err(AiInvalidationReason::RequestIdMismatch);
        };
        if let Err(reason) = verify_11_invariants(req, live, Some(connected_peer_ip), now) {
            if !req.consumed {
                req.state = AiApprovalState::Invalidated;
            }
            req.cancel_flag.store(true, Ordering::SeqCst);
            return Err(reason);
        }
        req.consumed = true;
        req.state = AiApprovalState::Consumed;
        let wire_body_bytes = std::mem::take(&mut req.snapshot.wire_body_bytes);
        Ok(AiSendPermit {
            request_id,
            peer_ip: connected_peer_ip,
            normalized_base_url: req.snapshot.normalized_base_url.clone(),
            wire_body_bytes,
            stream: req.snapshot.stream,
            max_output_bytes: req.snapshot.max_output_bytes,
            use_auth: req.snapshot.use_auth,
        })
    }

    pub fn cancel_request(&mut self, request_id: u64) -> bool {
        if let Some(pos) = self
            .pending
            .iter()
            .position(|r| r.snapshot.request_id == request_id)
        {
            let removed = self.pending.remove(pos);
            removed.cancel_flag.store(true, Ordering::SeqCst);
            self.release_bytes(removed.reserved_bytes);
            return true;
        }
        if let Some(pos) = self
            .queued
            .iter()
            .position(|r| r.snapshot.request_id == request_id)
        {
            let removed = self.queued.remove(pos);
            removed.cancel_flag.store(true, Ordering::SeqCst);
            self.release_bytes(removed.reserved_bytes);
            return true;
        }
        if let Some(pos) = self
            .active
            .iter()
            .position(|r| r.snapshot.request_id == request_id)
        {
            let mut req = self.active.remove(pos);
            req.cancelled = true;
            req.cancel_flag.store(true, Ordering::SeqCst);
            if !req.consumed {
                req.state = AiApprovalState::Invalidated;
            }
            self.finishing.push(req);
            return true;
        }
        false
    }

    pub fn mark_worker_finishing(&mut self, request_id: u64, completed_ok: bool) -> bool {
        if let Some(pos) = self
            .active
            .iter()
            .position(|r| r.snapshot.request_id == request_id)
        {
            let mut req = self.active.remove(pos);
            if completed_ok && req.consumed && !req.cancelled && !req.superseded {
                req.state = AiApprovalState::Completed;
            } else if !req.consumed {
                req.state = AiApprovalState::Invalidated;
            }
            self.finishing.push(req);
            return true;
        }
        false
    }

    pub fn release_finished(&mut self, request_id: u64) -> bool {
        if let Some(pos) = self
            .finishing
            .iter()
            .position(|r| r.snapshot.request_id == request_id)
        {
            let removed = self.finishing.remove(pos);
            self.release_bytes(removed.reserved_bytes);
            return true;
        }
        if let Some(pos) = self
            .active
            .iter()
            .position(|r| r.snapshot.request_id == request_id)
        {
            let removed = self.active.remove(pos);
            self.release_bytes(removed.reserved_bytes);
            return true;
        }
        false
    }

    pub fn request_state(&self, request_id: u64) -> Option<AiApprovalState> {
        self.pending
            .iter()
            .chain(self.queued.iter())
            .chain(self.active.iter())
            .chain(self.finishing.iter())
            .find(|r| r.snapshot.request_id == request_id)
            .map(|r| r.state)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn store_proposal(
        &mut self,
        request_id: u64,
        doc_id: u64,
        view_id: u64,
        source_text: &str,
        proposed_text: &str,
        diff_complete: bool,
    ) -> Result<u64, AiRuntimeError> {
        if !self.ai_enabled {
            return Err(AiRuntimeError::AiDisabled);
        }
        let estimated_needed = source_text
            .len()
            .checked_add(proposed_text.len())
            .and_then(|v| v.checked_add(AI_PROPOSAL_META_RESERVE_BYTES))
            .ok_or(AiRuntimeError::BudgetOverflow)?;

        self.can_admit_bytes(estimated_needed)?;

        #[cfg(any(test, feature = "gui-test"))]
        {
            self.owned_alloc_events += 1;
        }

        let mut src_owned = String::new();
        src_owned.reserve_exact(source_text.len());
        src_owned.push_str(source_text);
        let mut prop_owned = String::new();
        prop_owned.reserve_exact(proposed_text.len());
        prop_owned.push_str(proposed_text);

        self.insert_proposal_owned_checked(
            request_id,
            doc_id,
            view_id,
            src_owned,
            prop_owned,
            diff_complete,
        )
    }

    pub fn store_proposal_owned(
        &mut self,
        request_id: u64,
        doc_id: u64,
        view_id: u64,
        source_text: String,
        proposed_text: String,
        diff_complete: bool,
    ) -> Result<u64, AiRuntimeError> {
        if !self.ai_enabled {
            return Err(AiRuntimeError::AiDisabled);
        }
        self.insert_proposal_owned_checked(
            request_id,
            doc_id,
            view_id,
            source_text,
            proposed_text,
            diff_complete,
        )
    }

    fn insert_proposal_owned_checked(
        &mut self,
        request_id: u64,
        doc_id: u64,
        view_id: u64,
        source_text: String,
        proposed_text: String,
        diff_complete: bool,
    ) -> Result<u64, AiRuntimeError> {
        let actual_needed = source_text
            .capacity()
            .checked_add(proposed_text.capacity())
            .and_then(|v| v.checked_add(AI_PROPOSAL_META_RESERVE_BYTES))
            .and_then(|v| v.checked_add(std::mem::size_of::<AiProposalEntry>()))
            .ok_or(AiRuntimeError::BudgetOverflow)?;

        self.can_admit_bytes(actual_needed)?;

        let proposal_id = self.next_proposal_id;
        self.next_proposal_id = self.next_proposal_id.wrapping_add(1).max(1);

        let entry = AiProposalEntry {
            proposal_id,
            request_id,
            doc_id,
            view_id,
            profile_generation: self.profile_generation,
            ai_enable_generation: self.ai_enable_generation,
            source_text,
            proposed_text,
            diff_complete,
            reserved_bytes: actual_needed,
        };

        self.charge_bytes(actual_needed)?;
        self.proposals.push(entry);
        if self.proposals.len() > AI_MAX_PROPOSALS {
            let victim = self.proposals.remove(0);
            let victim_bytes = victim.reserved_bytes;
            drop(victim);
            self.release_bytes(victim_bytes);
        }
        Ok(proposal_id)
    }

    pub fn clear_proposals(&mut self) {
        let freed: usize = self.proposals.iter().map(|p| p.reserved_bytes).sum();
        self.proposals.clear();
        self.release_bytes(freed);
    }

    /// Removes a single stored proposal by `proposal_id` and releases its reserved bytes without
    /// cancelling unrelated active/pending requests in the same view (H-02).
    pub fn remove_proposal(&mut self, proposal_id: u64) -> bool {
        if let Some(idx) = self
            .proposals
            .iter()
            .position(|p| p.proposal_id == proposal_id)
        {
            let removed = self.proposals.remove(idx);
            let freed = removed.reserved_bytes;
            drop(removed);
            self.release_bytes(freed);
            true
        } else {
            false
        }
    }

    /// Acquires the single process-wide `/v1/models` in-flight slot and pre-reserves
    /// `AI_MODELS_INFLIGHT_RESERVE_BYTES` (604 KiB) strictly separate from `models_cache_reserved_bytes`
    /// (R2-H01 / R2-H03). Rejects with `ModelsFetchBusy` if another fetch is still alive.
    pub(crate) fn acquire_models_inflight_slot(
        &mut self,
    ) -> Result<(u64, u64, u64, u64, Arc<AtomicBool>), AiRuntimeError> {
        if !self.ai_enabled {
            return Err(AiRuntimeError::AiDisabled);
        }
        if self.models_inflight.is_some() {
            return Err(AiRuntimeError::ModelsFetchBusy);
        }
        self.charge_bytes(AI_MODELS_INFLIGHT_RESERVE_BYTES)?;
        self.models_generation = self.models_generation.wrapping_add(1);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.models_inflight = Some(ModelsInflightSlot {
            models_generation: self.models_generation,
            cancel_flag: Arc::clone(&cancel_flag),
            reserved_bytes: AI_MODELS_INFLIGHT_RESERVE_BYTES,
        });
        Ok((
            self.models_generation,
            self.ai_enable_generation,
            self.profile_generation,
            self.credential_generation,
            cancel_flag,
        ))
    }

    /// Completes and releases the in-flight `/v1/models` slot ONCE. Applies the new list ONLY if
    /// all generations match and the fetch was not cancelled; otherwise discards as stale while
    /// releasing ONLY the in-flight reservation (R2-H01 / R2-H03).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn complete_models_inflight_slot(
        &mut self,
        models_generation: u64,
        ai_enable_generation: u64,
        profile_generation: u64,
        credential_generation: u64,
        profile_id: String,
        cancel_flag: &AtomicBool,
        result: Result<Vec<String>, ()>,
    ) -> ModelsApplyOutcome {
        let Some(slot) = self.models_inflight.take() else {
            return ModelsApplyOutcome::StaleDiscarded;
        };
        debug_assert_eq!(slot.models_generation, models_generation);
        let inflight_bytes = slot.reserved_bytes;

        let is_current = self.ai_enabled
            && !cancel_flag.load(Ordering::SeqCst)
            && self.models_generation == models_generation
            && self.ai_enable_generation == ai_enable_generation
            && self.profile_generation == profile_generation
            && self.credential_generation == credential_generation;

        let mut net_release_bytes = inflight_bytes;
        let outcome = if !is_current {
            ModelsApplyOutcome::StaleDiscarded
        } else {
            match result {
                Err(()) => ModelsApplyOutcome::FailedCleared,
                Ok(mut models) => {
                    for m in &mut models {
                        m.shrink_to_fit();
                    }
                    models.shrink_to_fit();
                    let new_actual_bytes = models_actual_owned_bytes(&models, models.capacity());
                    if new_actual_bytes > AI_MODELS_CACHE_MAX_BYTES {
                        ModelsApplyOutcome::BudgetRejected
                    } else {
                        // Old cache + new cache coexist inside already-reserved
                        // `old_cache_bytes + inflight_bytes` (new_actual_bytes <= 148 KiB < 604 KiB).
                        // Bind the new cache to its own `ModelsCacheLease` (V-03) and transfer
                        // `new_actual_bytes` from `inflight_bytes` into `models_cache_reserved_bytes`.
                        // If no GUI snapshot holds `old`, dropping `old` + flushing immediately
                        // releases `old_cache_bytes`; if a GUI snapshot still holds `old`, both
                        // `old_cache_bytes` and `new_actual_bytes` remain reserved until `old` drops.
                        let new_cached = AiBudgetedModels::with_lease(
                            models,
                            Arc::clone(&self.deferred_models_release),
                            new_actual_bytes,
                        );
                        self.models_cache_reserved_bytes = self
                            .models_cache_reserved_bytes
                            .saturating_add(new_actual_bytes);
                        let old = std::mem::replace(&mut self.cached_models, new_cached);
                        self.models_cached_profile_id = Some(profile_id);
                        net_release_bytes = inflight_bytes.saturating_sub(new_actual_bytes);
                        drop(old);
                        ModelsApplyOutcome::Applied
                    }
                }
            }
        };

        // Release net in-flight reservation ONCE, then flush any immediately-dropped old cache.
        self.release_bytes(net_release_bytes);
        self.flush_deferred_models_releases();
        outcome
    }

    pub fn reserve_diff_budget(&mut self) -> Result<(), AiRuntimeError> {
        if !self.ai_enabled {
            return Err(AiRuntimeError::AiDisabled);
        }
        self.charge_bytes(AI_DIFF_BUDGET_BYTES)?;
        self.active_diff_reserved_bytes = self
            .active_diff_reserved_bytes
            .saturating_add(AI_DIFF_BUDGET_BYTES);
        Ok(())
    }

    pub fn release_diff_budget(&mut self) {
        if self.active_diff_reserved_bytes >= AI_DIFF_BUDGET_BYTES {
            self.active_diff_reserved_bytes -= AI_DIFF_BUDGET_BYTES;
            self.release_bytes(AI_DIFF_BUDGET_BYTES);
        }
    }
}

/// RAII lease for the single process-wide `/v1/models` fetch (R2-H01).
/// Guarantees the 604 KiB in-flight reservation is released ONCE upon completion, error, cancel,
/// timeout, or panic—and NEVER before the caller drops its owned receive/parse buffers.
pub struct ModelsFetchLease {
    runtime: Arc<Mutex<AiRuntime>>,
    models_generation: u64,
    ai_enable_generation: u64,
    profile_generation: u64,
    credential_generation: u64,
    profile_id: String,
    cancel_flag: Arc<AtomicBool>,
    released: bool,
}

impl ModelsFetchLease {
    pub fn cancel_flag(&self) -> &Arc<AtomicBool> {
        &self.cancel_flag
    }

    pub const fn models_generation(&self) -> u64 {
        self.models_generation
    }

    pub fn finish(mut self, result: Result<Vec<String>, ()>) -> ModelsApplyOutcome {
        self.released = true;
        if let Ok(mut rt) = self.runtime.lock() {
            rt.complete_models_inflight_slot(
                self.models_generation,
                self.ai_enable_generation,
                self.profile_generation,
                self.credential_generation,
                std::mem::take(&mut self.profile_id),
                &self.cancel_flag,
                result,
            )
        } else {
            ModelsApplyOutcome::FailedCleared
        }
    }
}

impl Drop for ModelsFetchLease {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            if let Ok(mut rt) = self.runtime.lock() {
                let _ = rt.complete_models_inflight_slot(
                    self.models_generation,
                    self.ai_enable_generation,
                    self.profile_generation,
                    self.credential_generation,
                    std::mem::take(&mut self.profile_id),
                    &self.cancel_flag,
                    Err(()),
                );
            }
        }
    }
}

/// RAII lease ensuring a chat background worker ALWAYS releases its reservation upon exit—including
/// on error or panic—and NEVER before dropping owned buffers (B-02 & B-05).
pub struct AiWorkerLease {
    runtime: Arc<Mutex<AiRuntime>>,
    request_id: u64,
    completed_ok: bool,
}

impl AiWorkerLease {
    pub fn new(runtime: Arc<Mutex<AiRuntime>>, request_id: u64) -> Self {
        Self {
            runtime,
            request_id,
            completed_ok: false,
        }
    }

    pub fn mark_completed_ok(&mut self) {
        self.completed_ok = true;
    }
}

impl Drop for AiWorkerLease {
    fn drop(&mut self) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.mark_worker_finishing(self.request_id, self.completed_ok);
            rt.release_finished(self.request_id);
        }
    }
}

/// RAII lease for a tracked DNS helper worker (R2-H02).
/// Guarantees `AI_DNS_WORKER_RESERVE_BYTES` is held until the OS DNS thread actually exits and
/// drops its result, even after the caller timed out or cancelled.
pub(crate) struct DnsWorkerLease {
    runtime: Arc<Mutex<AiRuntime>>,
}

impl Drop for DnsWorkerLease {
    fn drop(&mut self) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.release_dns_worker_bytes();
        }
    }
}

/// RAII budget lease tying the exact lifetime of any AI UI-owned or transient buffer to its
/// pre-reserved slice of the shared 8 MiB `AiRuntime` budget (H-01 / H-02).
/// Released exactly once on `Drop` (normal exit, cancel, error, panic, channel drop, window close).
pub struct AiBudgetLease {
    runtime: Arc<Mutex<AiRuntime>>,
    bytes: usize,
}

impl fmt::Debug for AiBudgetLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiBudgetLease")
            .field("bytes", &self.bytes)
            .finish()
    }
}

impl AiBudgetLease {
    /// Pre-reserves `bytes` BEFORE allocating or cloning any buffer.
    pub fn acquire(runtime: &Arc<Mutex<AiRuntime>>, bytes: usize) -> Result<Self, AiRuntimeError> {
        {
            let mut rt = runtime.lock().map_err(|_| AiRuntimeError::InvalidState)?;
            rt.reserve_ui_bytes(bytes)?;
        }
        Ok(Self {
            runtime: Arc::clone(runtime),
            bytes,
        })
    }

    pub const fn bytes(&self) -> usize {
        self.bytes
    }

    /// Reserves additional bytes BEFORE growing/reallocating (accounts for coexistence peak).
    pub fn grow_checked(&mut self, extra_bytes: usize) -> Result<(), AiRuntimeError> {
        if extra_bytes == 0 {
            return Ok(());
        }
        let next = self
            .bytes
            .checked_add(extra_bytes)
            .ok_or(AiRuntimeError::BudgetOverflow)?;
        {
            let mut rt = self
                .runtime
                .lock()
                .map_err(|_| AiRuntimeError::InvalidState)?;
            rt.reserve_ui_bytes(extra_bytes)?;
        }
        self.bytes = next;
        Ok(())
    }

    /// Shrinks the lease after releasing/dropping part of the owned buffer.
    pub fn shrink_to(&mut self, new_bytes: usize) {
        if new_bytes < self.bytes {
            let delta = self.bytes - new_bytes;
            self.bytes = new_bytes;
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.release_ui_bytes(delta);
        }
    }
}

impl Drop for AiBudgetLease {
    fn drop(&mut self) {
        if self.bytes > 0 {
            let freed = self.bytes;
            self.bytes = 0;
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.release_ui_bytes(freed);
        }
    }
}

/// Inner storage for [`AiBudgeted<T>`].
/// Field order is load-bearing: Rust drops fields in declaration order, so `value` is ALWAYS
/// dropped and freed BEFORE `_lease` releases its reservation back to `AiRuntime` (R2-H01 / V-04).
struct AiBudgetedInner<T> {
    value: T,
    _lease: AiBudgetLease,
}

/// Budget-bound shared ownership handle (R2-H01 / V-04).
///
/// The underlying `AiBudgetLease` is structurally bound to `T`: cloning shares ownership of both
/// the data and the budget reservation, and the reservation CANNOT be released until the very last
/// owner of `AiBudgeted<T>` is dropped (whether in GUI, background worker, or channel).
/// Never exposes a bare `Arc<T>` or `Arc<str>` that could outlive its budget lease.
pub struct AiBudgeted<T> {
    inner: Arc<AiBudgetedInner<T>>,
}

impl<T> Clone for AiBudgeted<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T> Deref for AiBudgeted<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.inner.value
    }
}

impl<T: fmt::Debug> fmt::Debug for AiBudgeted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiBudgeted")
            .field("value", &self.inner.value)
            .field("reserved_bytes", &self.inner._lease.bytes())
            .finish()
    }
}

impl<T> AiBudgeted<T> {
    /// Wraps `value` together with its pre-acquired `lease`.
    pub fn new(value: T, lease: AiBudgetLease) -> Self {
        Self {
            inner: Arc::new(AiBudgetedInner {
                value,
                _lease: lease,
            }),
        }
    }

    pub fn reserved_bytes(&self) -> usize {
        self.inner._lease.bytes()
    }

    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }
}

/// Budget-bound shared UTF-8 string (R2-H01 / V-04).
/// Moves `String` directly without `String -> Arc<str>` copy/coexistence overhead.
pub type AiBudgetedStr = AiBudgeted<String>;

impl AiBudgetedStr {
    /// Pre-reserves `s.len()` bytes BEFORE allocating a new owned `String`.
    pub fn from_str_checked(
        runtime: &Arc<Mutex<AiRuntime>>,
        s: &str,
    ) -> Result<Self, AiRuntimeError> {
        let lease = AiBudgetLease::acquire(runtime, s.len())?;
        Ok(Self::new(s.to_owned(), lease))
    }

    /// Pre-reserves the exact heap capacity (`capacity().max(len())`) and moves an existing
    /// `String` directly with 0 B copy and 0 `shrink_to_fit()` temporary reallocation (V-04 / NB-02).
    pub fn from_string_checked(
        runtime: &Arc<Mutex<AiRuntime>>,
        text: String,
    ) -> Result<Self, AiRuntimeError> {
        let lease = AiBudgetLease::acquire(runtime, text.capacity().max(text.len()))?;
        Ok(Self::new(text, lease))
    }

    /// Pre-reserves `capacity().max(len()) + extra_bytes` and moves an existing `String`
    /// with 0 B copy and 0 `shrink_to_fit()` temporary reallocation (NB-02).
    pub fn from_string_with_extra_checked(
        runtime: &Arc<Mutex<AiRuntime>>,
        text: String,
        extra_bytes: usize,
    ) -> Result<Self, AiRuntimeError> {
        let total = text
            .capacity()
            .max(text.len())
            .checked_add(extra_bytes)
            .ok_or(AiRuntimeError::BudgetOverflow)?;
        let lease = AiBudgetLease::acquire(runtime, total)?;
        Ok(Self::new(text, lease))
    }
}

struct ModelsCacheLease {
    deferred_release: Arc<AtomicUsize>,
    bytes: usize,
}

impl Drop for ModelsCacheLease {
    fn drop(&mut self) {
        if self.bytes > 0 {
            let freed = self.bytes;
            self.bytes = 0;
            self.deferred_release.fetch_add(freed, Ordering::SeqCst);
        }
    }
}

/// Field order is load-bearing: `models` is dropped BEFORE `_lease` records the release (V-03).
struct AiBudgetedModelsInner {
    models: Vec<String>,
    _lease: Option<ModelsCacheLease>,
}

/// Budget-bound shared handle for cached `/v1/models` results (V-03).
/// Ensures that even if `AiRuntime` clears or replaces its cache slot, the old cache's budget
/// reservation remains active until the very last shared handle (e.g. GUI snapshot) is dropped.
#[derive(Clone)]
pub struct AiBudgetedModels {
    inner: Arc<AiBudgetedModelsInner>,
}

impl fmt::Debug for AiBudgetedModels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiBudgetedModels")
            .field("len", &self.inner.models.len())
            .field(
                "reserved_bytes",
                &self.inner._lease.as_ref().map_or(0, |l| l.bytes),
            )
            .finish()
    }
}

impl Deref for AiBudgetedModels {
    type Target = [String];

    fn deref(&self) -> &Self::Target {
        &self.inner.models
    }
}

impl AiBudgetedModels {
    pub fn empty() -> Self {
        Self {
            inner: Arc::new(AiBudgetedModelsInner {
                models: Vec::new(),
                _lease: None,
            }),
        }
    }

    pub(crate) fn with_lease(
        models: Vec<String>,
        deferred_release: Arc<AtomicUsize>,
        bytes: usize,
    ) -> Self {
        Self {
            inner: Arc::new(AiBudgetedModelsInner {
                models,
                _lease: if bytes > 0 {
                    Some(ModelsCacheLease {
                        deferred_release,
                        bytes,
                    })
                } else {
                    None
                },
            }),
        }
    }

    pub fn as_slice(&self) -> &[String] {
        &self.inner.models
    }

    pub fn reserved_bytes(&self) -> usize {
        self.inner._lease.as_ref().map_or(0, |l| l.bytes)
    }

    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }
}

struct AuxWorkerLease {
    runtime: Arc<Mutex<AiRuntime>>,
}

impl Drop for AuxWorkerLease {
    fn drop(&mut self) {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.release_aux_worker_bytes();
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ShutdownReport {
    pub joined_chat_workers: usize,
    pub joined_dns_workers: usize,
    pub joined_aux_workers: usize,
    pub remaining_chat_workers: usize,
    pub remaining_dns_workers: usize,
    pub remaining_aux_workers: usize,
    /// True if an in-flight `/v1/models` fetch was still running when `max_wait` elapsed (R3-M02).
    pub remaining_models_fetch: bool,
}

impl ShutdownReport {
    pub const fn all_finished(&self) -> bool {
        self.remaining_chat_workers == 0
            && self.remaining_dns_workers == 0
            && self.remaining_aux_workers == 0
            && !self.remaining_models_fetch
    }
}

/// Worker registry and shutdown linearization state guarded by `AiProcessRuntime::workers` (R3-M01).
/// Strict lock acquisition order across the entire crate: ALWAYS `workers` -> `inner` (`AiRuntime`).
#[derive(Default)]
struct WorkerRegistry {
    shutting_down: bool,
    chat_workers: Vec<(u64, JoinHandle<()>)>,
    dns_workers: Vec<JoinHandle<()>>,
    aux_workers: Vec<JoinHandle<()>>,
}

impl WorkerRegistry {
    fn reap_finished_locked(&mut self) -> (usize, usize, usize) {
        let mut done_chat = Vec::new();
        let mut i = 0;
        while i < self.chat_workers.len() {
            if self.chat_workers[i].1.is_finished() {
                done_chat.push(self.chat_workers.remove(i).1);
            } else {
                i += 1;
            }
        }
        let mut done_dns = Vec::new();
        let mut j = 0;
        while j < self.dns_workers.len() {
            if self.dns_workers[j].is_finished() {
                done_dns.push(self.dns_workers.remove(j));
            } else {
                j += 1;
            }
        }
        let mut done_aux = Vec::new();
        let mut k = 0;
        while k < self.aux_workers.len() {
            if self.aux_workers[k].is_finished() {
                done_aux.push(self.aux_workers.remove(k));
            } else {
                k += 1;
            }
        }
        let c = done_chat.len();
        let d = done_dns.len();
        let a = done_aux.len();
        for h in done_chat {
            let _ = h.join();
        }
        for h in done_dns {
            let _ = h.join();
        }
        for h in done_aux {
            let _ = h.join();
        }
        (c, d, a)
    }

    fn total_live(&self, models_inflight: bool) -> usize {
        self.chat_workers.len()
            + self.dns_workers.len()
            + self.aux_workers.len()
            + usize::from(models_inflight)
    }
}

/// Process-wide shared `AiRuntime` + bounded tracked worker manager across chat, DNS, and models
/// (B-05 / R2-H01 / R2-H02 / R3-M01 / R3-M02).
///
/// Linearization point for shutdown vs admission (R3-M01):
/// `workers` (`Mutex<WorkerRegistry>`) is the single synchronization boundary for both
/// `shutting_down` and worker/models admission. Lock order is strictly `workers` -> `inner`.
pub struct AiProcessRuntime {
    inner: Arc<Mutex<AiRuntime>>,
    workers: Mutex<WorkerRegistry>,
}

static GLOBAL_AI_PROCESS_RUNTIME: OnceLock<Arc<AiProcessRuntime>> = OnceLock::new();

impl AiProcessRuntime {
    /// Returns the single process-wide shared `AiProcessRuntime` instance.
    pub fn global() -> &'static Arc<Self> {
        GLOBAL_AI_PROCESS_RUNTIME.get_or_init(|| {
            Arc::new(Self {
                inner: Arc::new(Mutex::new(AiRuntime::new())),
                workers: Mutex::new(WorkerRegistry::default()),
            })
        })
    }

    /// Test-only isolated instance so unit/integration tests do not interfere with each other.
    #[cfg(any(test, feature = "gui-test"))]
    pub fn new_isolated_for_test() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(Mutex::new(AiRuntime::new())),
            workers: Mutex::new(WorkerRegistry::default()),
        })
    }

    pub fn runtime(&self) -> &Arc<Mutex<AiRuntime>> {
        &self.inner
    }

    pub fn is_shutting_down(&self) -> bool {
        self.workers.lock().map_or(true, |g| g.shutting_down)
    }

    pub fn reap_finished_workers(&self) -> usize {
        let Ok(mut guard) = self.workers.lock() else {
            return 0;
        };
        let (c, d, a) = guard.reap_finished_locked();
        c + d + a
    }

    pub fn tracked_aux_worker_count(&self) -> usize {
        let Ok(mut guard) = self.workers.lock() else {
            return 0;
        };
        let _ = guard.reap_finished_locked();
        guard.aux_workers.len()
    }

    /// Spawns a bounded, tracked UI auxiliary worker (pre-send DNS preparation or `/v1/models`
    /// wrapper, H-03 / V-01) strictly inside the process-wide `AI_MAX_FINISHING = 8` cap
    /// (`AI_MAX_AUX_WORKERS = 2`).
    /// Requires `AI_MAX_DNS_WORKERS + 1` headroom in `total_live` so an aux worker acquiring a
    /// nested DNS worker or `/v1/models` slot can NEVER deadlock against the global cap of 8.
    /// Strict lock order: `workers` -> `inner`.
    pub fn spawn_tracked_aux_worker<F>(
        self: &Arc<Self>,
        name: &str,
        task: F,
    ) -> Result<(), AiRuntimeError>
    where
        F: FnOnce() + Send + 'static,
    {
        let mut wguard = self
            .workers
            .lock()
            .map_err(|_| AiRuntimeError::InvalidState)?;
        if wguard.shutting_down {
            return Err(AiRuntimeError::ShuttingDown);
        }
        let _ = wguard.reap_finished_locked();
        if wguard.aux_workers.len() >= AI_MAX_AUX_WORKERS {
            return Err(AiRuntimeError::AuxWorkerBusy {
                max: AI_MAX_AUX_WORKERS,
            });
        }
        {
            let mut rt = self
                .inner
                .lock()
                .map_err(|_| AiRuntimeError::InvalidState)?;
            let max_before_aux = AI_MAX_FINISHING.saturating_sub(AI_MAX_DNS_WORKERS + 1);
            if wguard.total_live(rt.is_models_fetch_inflight()) > max_before_aux {
                return Err(AiRuntimeError::AuxWorkerBusy {
                    max: AI_MAX_AUX_WORKERS,
                });
            }
            rt.reserve_aux_worker_bytes()?;
        }

        let rt_arc = Arc::clone(&self.inner);
        let spawn_res = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let _lease = AuxWorkerLease { runtime: rt_arc };
                task();
            });
        match spawn_res {
            Ok(handle) => {
                wguard.aux_workers.push(handle);
                Ok(())
            }
            Err(_) => {
                if let Ok(mut rt) = self.inner.lock() {
                    rt.release_aux_worker_bytes();
                }
                Err(AiRuntimeError::WorkerSpawnFailed)
            }
        }
    }

    pub fn tracked_worker_count(&self) -> usize {
        let Ok(mut guard) = self.workers.lock() else {
            return 0;
        };
        let _ = guard.reap_finished_locked();
        guard.chat_workers.len()
    }

    pub fn tracked_dns_worker_count(&self) -> usize {
        let Ok(mut guard) = self.workers.lock() else {
            return 0;
        };
        let _ = guard.reap_finished_locked();
        guard.dns_workers.len()
    }

    /// Begins a single process-wide `/v1/models` fetch under `ModelsFetchLease` (R2-H01 / R3-M01).
    /// Checks `shutting_down` inside `workers` lock so shutdown and admission are strictly linearized.
    pub fn begin_models_fetch(
        self: &Arc<Self>,
        profile_id: &str,
    ) -> Result<ModelsFetchLease, AiRuntimeError> {
        let mut wguard = self
            .workers
            .lock()
            .map_err(|_| AiRuntimeError::InvalidState)?;
        if wguard.shutting_down {
            return Err(AiRuntimeError::ShuttingDown);
        }
        let _ = wguard.reap_finished_locked();
        let mut rt = self
            .inner
            .lock()
            .map_err(|_| AiRuntimeError::InvalidState)?;
        if wguard.total_live(rt.is_models_fetch_inflight()) >= AI_MAX_FINISHING {
            return Err(AiRuntimeError::FinishingCapacityFull {
                max: AI_MAX_FINISHING,
            });
        }
        let (m_gen, e_gen, p_gen, c_gen, cancel_flag) = rt.acquire_models_inflight_slot()?;
        Ok(ModelsFetchLease {
            runtime: Arc::clone(&self.inner),
            models_generation: m_gen,
            ai_enable_generation: e_gen,
            profile_generation: p_gen,
            credential_generation: c_gen,
            profile_id: profile_id.to_owned(),
            cancel_flag,
            released: false,
        })
    }

    /// Spawns a bounded, tracked DNS helper worker under the shared process-wide cap
    /// (`AI_MAX_DNS_WORKERS = 2`, total workers `<= AI_MAX_FINISHING = 8`, R2-H02 / R3-M01).
    /// Checks `shutting_down` inside `workers` lock so shutdown and admission are strictly linearized.
    pub(crate) fn spawn_tracked_dns_worker<F>(
        self: &Arc<Self>,
        task: F,
    ) -> Result<(), AiRuntimeError>
    where
        F: FnOnce() + Send + 'static,
    {
        let mut wguard = self
            .workers
            .lock()
            .map_err(|_| AiRuntimeError::InvalidState)?;
        if wguard.shutting_down {
            return Err(AiRuntimeError::ShuttingDown);
        }
        let _ = wguard.reap_finished_locked();
        if wguard.dns_workers.len() >= AI_MAX_DNS_WORKERS {
            return Err(AiRuntimeError::DnsWorkerBusy {
                max: AI_MAX_DNS_WORKERS,
            });
        }
        {
            let mut rt = self
                .inner
                .lock()
                .map_err(|_| AiRuntimeError::InvalidState)?;
            if wguard.total_live(rt.is_models_fetch_inflight()) >= AI_MAX_FINISHING {
                return Err(AiRuntimeError::DnsWorkerBusy {
                    max: AI_MAX_DNS_WORKERS,
                });
            }
            rt.reserve_dns_worker_bytes()?;
        }

        let rt_arc = Arc::clone(&self.inner);
        let spawn_res = std::thread::Builder::new()
            .name("momiji-ai-dns".to_owned())
            .spawn(move || {
                let _lease = DnsWorkerLease { runtime: rt_arc };
                task();
            });
        match spawn_res {
            Ok(handle) => {
                wguard.dns_workers.push(handle);
                Ok(())
            }
            Err(_) => {
                if let Ok(mut rt) = self.inner.lock() {
                    rt.release_dns_worker_bytes();
                }
                Err(AiRuntimeError::WorkerSpawnFailed)
            }
        }
    }

    /// Spawns a bounded, tracked background worker for a registered active `request_id`.
    /// Checks `shutting_down` inside `workers` lock so shutdown and admission are strictly linearized
    /// (R2-H02 §4.3 / R3-M01).
    pub fn spawn_tracked_worker<F>(
        self: &Arc<Self>,
        request_id: u64,
        task: F,
    ) -> Result<(), AiRuntimeError>
    where
        F: FnOnce(&Arc<Mutex<AiRuntime>>, &mut AiWorkerLease) + Send + 'static,
    {
        let mut wguard = self
            .workers
            .lock()
            .map_err(|_| AiRuntimeError::InvalidState)?;
        if wguard.shutting_down {
            return Err(AiRuntimeError::ShuttingDown);
        }
        let _ = wguard.reap_finished_locked();
        if wguard.chat_workers.iter().any(|(id, _)| *id == request_id) {
            return Err(AiRuntimeError::DuplicateWorker);
        }
        {
            let rt = self
                .inner
                .lock()
                .map_err(|_| AiRuntimeError::InvalidState)?;
            if !rt.has_active_request(request_id) {
                return Err(AiRuntimeError::NotFound);
            }
            if wguard.total_live(rt.is_models_fetch_inflight()) >= AI_MAX_FINISHING {
                return Err(AiRuntimeError::FinishingCapacityFull {
                    max: AI_MAX_FINISHING,
                });
            }
        }

        let rt_arc = Arc::clone(&self.inner);
        let spawn_res = std::thread::Builder::new()
            .name(format!("momiji-ai-{request_id}"))
            .spawn(move || {
                let mut lease = AiWorkerLease::new(Arc::clone(&rt_arc), request_id);
                task(&rt_arc, &mut lease);
                drop(lease);
            });
        match spawn_res {
            Ok(handle) => {
                wguard.chat_workers.push((request_id, handle));
                Ok(())
            }
            Err(_) => {
                if let Ok(mut rt) = self.inner.lock() {
                    rt.mark_worker_finishing(request_id, false);
                    rt.release_finished(request_id);
                }
                Err(AiRuntimeError::WorkerSpawnFailed)
            }
        }
    }

    /// Atomically transitions the runtime into `shutting_down` under `workers` -> `inner` lock order
    /// (R3-M01), cancels all chat requests and any in-flight `/v1/models` fetch, and waits up to
    /// `max_wait` for chat workers, DNS workers, AND in-flight `/v1/models` fetch to finish (R3-M02).
    /// Never force-releases reservations on timeout; delayed completions release once via RAII.
    pub fn shutdown_with_timeout(&self, max_wait: Duration) -> ShutdownReport {
        // Linearization point: acquire `workers` -> `inner` to atomically block all new admissions
        // and signal cancellation to every already-admitted request and in-flight models fetch.
        {
            if let Ok(mut wguard) = self.workers.lock() {
                wguard.shutting_down = true;
                if let Ok(mut rt) = self.inner.lock() {
                    rt.set_ai_enabled(false);
                }
            } else if let Ok(mut rt) = self.inner.lock() {
                rt.set_ai_enabled(false);
            }
        }

        let deadline = Instant::now() + max_wait;
        let mut report = ShutdownReport::default();

        loop {
            let (jc, jd, ja, rem_c, rem_d, rem_a, rem_m) = {
                let Ok(mut wguard) = self.workers.lock() else {
                    break;
                };
                let (c, d, a) = wguard.reap_finished_locked();
                let m_inflight = self
                    .inner
                    .lock()
                    .is_ok_and(|rt| rt.is_models_fetch_inflight());
                (
                    c,
                    d,
                    a,
                    wguard.chat_workers.len(),
                    wguard.dns_workers.len(),
                    wguard.aux_workers.len(),
                    m_inflight,
                )
            };
            report.joined_chat_workers += jc;
            report.joined_dns_workers += jd;
            report.joined_aux_workers += ja;
            report.remaining_chat_workers = rem_c;
            report.remaining_dns_workers = rem_d;
            report.remaining_aux_workers = rem_a;
            report.remaining_models_fetch = rem_m;
            if report.all_finished() || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        report
    }

    /// Convenience wrapper waiting up to 5 seconds for tracked workers during shutdown.
    pub fn shutdown_and_join_all(&self) -> ShutdownReport {
        self.shutdown_with_timeout(Duration::from_secs(5))
    }
}

fn verify_11_invariants(
    req: &ManagedRequest,
    live: &AiLiveVerificationContext,
    connected_peer_ip: Option<IpAddr>,
    now: Instant,
) -> Result<(), AiInvalidationReason> {
    if !live.ai_enabled {
        return Err(AiInvalidationReason::AiDisabled);
    }
    if live.ai_enable_generation != req.snapshot.ai_enable_generation {
        return Err(AiInvalidationReason::AiEnableGenerationMismatch);
    }
    if live.profile_id != req.snapshot.profile_id
        || live.profile_generation != req.snapshot.profile_generation
    {
        return Err(AiInvalidationReason::ProfileChanged);
    }
    if live.credential_generation != req.snapshot.credential_generation {
        return Err(AiInvalidationReason::CredentialChanged);
    }
    if live.model != req.snapshot.model || live.normalized_url != req.snapshot.normalized_url {
        return Err(AiInvalidationReason::ModelOrUrlChanged);
    }
    if now > req.snapshot.expires_at {
        return Err(AiInvalidationReason::ApprovalExpired);
    }
    if req.state != AiApprovalState::PreSendReverifying {
        return Err(AiInvalidationReason::InvalidState);
    }
    if req.consumed {
        return Err(AiInvalidationReason::AlreadyConsumed);
    }
    if req.cancelled || req.cancel_flag.load(Ordering::SeqCst) {
        return Err(AiInvalidationReason::Cancelled);
    }
    if req.superseded {
        return Err(AiInvalidationReason::Superseded);
    }
    if live.target_binding != req.snapshot.target_binding {
        return Err(AiInvalidationReason::TargetBindingMismatch);
    }
    if req.snapshot.verified_ips.is_empty()
        || req.snapshot.verified_ips.len() > AI_DNS_MAX_UNIQUE_IPS
    {
        return Err(AiInvalidationReason::VerifiedIpsMismatch);
    }
    if let Some(peer) = connected_peer_ip {
        let norm_peer = normalize_ip_addr(peer);
        if !req.snapshot.verified_ips.contains(&norm_peer) {
            return Err(AiInvalidationReason::VerifiedIpsMismatch);
        }
    }
    let actual_sha = sha256_bytes(&req.snapshot.wire_body_bytes);
    if actual_sha != req.snapshot.exact_body_sha256 {
        return Err(AiInvalidationReason::WireBodyDigestMismatch);
    }
    Ok(())
}
