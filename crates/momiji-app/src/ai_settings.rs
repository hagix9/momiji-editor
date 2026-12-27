// SPDX-License-Identifier: Apache-2.0

//! Phase 8-5-2: AI settings, connection profiles, finite timeouts, and strict URL validation.
//!
//! Security invariants:
//! - AI is strictly OFF by default (`enabled == false`), including when loading legacy settings
//!   files that contain no AI keys.
//! - URL validation here is **purely syntactic** and performs **zero DNS lookups** and **zero
//!   network I/O** (`phase-8-5-security.md` §2.2-2.3).
//! - API keys / secrets are NEVER stored in `AiSettings`, `AiConnectionProfile`, or
//!   `SettingsLayer`.

use std::fmt;
use std::time::Duration;

use url::Url;

use crate::ai_credentials::{CredentialError, CredentialStore};
use crate::settings::SettingsLayer;

pub const AI_MAX_PROFILES: usize = 8;
pub const AI_MAX_PROFILE_ID_BYTES: usize = 64;
pub const AI_MAX_PROFILE_NAME_BYTES: usize = 128;
pub const AI_MAX_BASE_URL_BYTES: usize = 512;
pub const AI_MAX_MODEL_NAME_BYTES: usize = 256;

pub const AI_MAX_INPUT_BYTES: usize = 64 * 1024;
pub const AI_MAX_INSTRUCTION_BYTES: usize = 4 * 1024;
pub const AI_MAX_SYSTEM_PROMPT_BYTES: usize = 4 * 1024;
pub const AI_MAX_OUTPUT_BYTES: usize = 128 * 1024;

pub const AI_CONNECT_TIMEOUT_DEFAULT_SECS: u64 = 10;
pub const AI_CONNECT_TIMEOUT_MIN_SECS: u64 = 3;
pub const AI_CONNECT_TIMEOUT_MAX_SECS: u64 = 30;

pub const AI_FIRST_BYTE_TIMEOUT_DEFAULT_SECS: u64 = 30;
pub const AI_FIRST_BYTE_TIMEOUT_MIN_SECS: u64 = 5;
pub const AI_FIRST_BYTE_TIMEOUT_MAX_SECS: u64 = 180;

pub const AI_IDLE_CHUNK_TIMEOUT_DEFAULT_SECS: u64 = 15;
pub const AI_IDLE_CHUNK_TIMEOUT_MIN_SECS: u64 = 5;
pub const AI_IDLE_CHUNK_TIMEOUT_MAX_SECS: u64 = 60;

pub const AI_TOTAL_TIMEOUT_DEFAULT_SECS: u64 = 120;
pub const AI_TOTAL_TIMEOUT_MIN_SECS: u64 = 15;
pub const AI_TOTAL_TIMEOUT_MAX_SECS: u64 = 600;

pub const AI_QUEUE_TIMEOUT_FIXED_SECS: u64 = 30;

pub const AI_ENABLED_KEY: &str = "ai.enabled";
pub const AI_ACTIVE_PROFILE_KEY: &str = "ai.active_profile_id";
pub const AI_PROFILE_COUNT_KEY: &str = "ai.profile_count";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AiScheme {
    Http,
    Https,
}

impl AiScheme {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }

    pub const fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AiUrlError {
    Empty,
    TooLong { len: usize, max: usize },
    ControlOrWhitespaceChar,
    BackslashDisallowed,
    UserInfoDisallowed,
    QueryDisallowed,
    FragmentDisallowed,
    AmbiguousPercentEncoding,
    ParentDirSegmentDisallowed,
    UnsupportedScheme(String),
    MissingHost,
    TrailingDotHost,
    InvalidPort,
    ParseFailed(String),
}

impl fmt::Display for AiUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "URL is empty"),
            Self::TooLong { len, max } => write!(f, "URL length {len} exceeds maximum {max} bytes"),
            Self::ControlOrWhitespaceChar => {
                write!(f, "URL contains control or whitespace characters")
            }
            Self::BackslashDisallowed => write!(f, "URL contains disallowed backslash"),
            Self::UserInfoDisallowed => write!(f, "URL userinfo (user:pass@) is not allowed"),
            Self::QueryDisallowed => write!(f, "URL query string is not allowed"),
            Self::FragmentDisallowed => write!(f, "URL fragment is not allowed"),
            Self::AmbiguousPercentEncoding => {
                write!(f, "URL contains ambiguous or invalid percent-encoding")
            }
            Self::ParentDirSegmentDisallowed => {
                write!(f, "URL contains disallowed '..' path segment")
            }
            Self::UnsupportedScheme(s) => write!(f, "unsupported URL scheme '{s}'"),
            Self::MissingHost => write!(f, "URL is missing a host"),
            Self::TrailingDotHost => write!(f, "URL host with trailing dot is not allowed"),
            Self::InvalidPort => write!(f, "URL port is invalid"),
            Self::ParseFailed(msg) => write!(f, "URL parse failed: {msg}"),
        }
    }
}

impl std::error::Error for AiUrlError {}

/// Strictly validated and normalized OpenAI-compatible base URL.
/// Constructed purely via syntactic validation (zero DNS / zero network I/O).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NormalizedBaseUrl {
    scheme: AiScheme,
    /// Original normalized hostname (without brackets for IPv6, lowercase ASCII).
    host: String,
    /// Host formatted for URI authority (brackets around IPv6 literals).
    authority_host: String,
    port: u16,
    /// Normalized base path without trailing slash (e.g. `"/v1"` or `"/custom/v1"`).
    base_path: String,
    /// Canonical normalized base URL (`scheme://authority_host:port{base_path}`).
    canonical_base: String,
}

impl NormalizedBaseUrl {
    pub const fn scheme(&self) -> AiScheme {
        self.scheme
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn authority_host(&self) -> &str {
        &self.authority_host
    }

    pub const fn port(&self) -> u16 {
        self.port
    }

    pub fn base_path(&self) -> &str {
        &self.base_path
    }

    pub fn canonical_base(&self) -> &str {
        &self.canonical_base
    }

    pub fn chat_completions_path(&self) -> String {
        format!("{}/chat/completions", self.base_path)
    }

    pub fn models_path(&self) -> String {
        format!("{}/models", self.base_path)
    }

    pub fn chat_completions_url(&self) -> String {
        format!("{}/chat/completions", self.canonical_base)
    }

    pub fn models_url(&self) -> String {
        format!("{}/models", self.canonical_base)
    }

    pub fn host_header_value(&self) -> String {
        if self.port == self.scheme.default_port() {
            self.authority_host.clone()
        } else {
            format!("{}:{}", self.authority_host, self.port)
        }
    }
}

/// Strictly validates and normalizes an AI `base_url` using pure syntax checks (zero DNS).
pub fn validate_and_normalize_base_url(raw: &str) -> Result<NormalizedBaseUrl, AiUrlError> {
    if raw.is_empty() {
        return Err(AiUrlError::Empty);
    }
    if raw.len() > AI_MAX_BASE_URL_BYTES {
        return Err(AiUrlError::TooLong {
            len: raw.len(),
            max: AI_MAX_BASE_URL_BYTES,
        });
    }

    // Pre-parse strict raw checks (before `url::Url::parse` can normalize anything away).
    for b in raw.bytes() {
        if b <= 0x1F || b == 0x7F || b.is_ascii_whitespace() {
            return Err(AiUrlError::ControlOrWhitespaceChar);
        }
        if b == b'\\' {
            return Err(AiUrlError::BackslashDisallowed);
        }
        if b == b'?' {
            return Err(AiUrlError::QueryDisallowed);
        }
        if b == b'#' {
            return Err(AiUrlError::FragmentDisallowed);
        }
        if b == b'@' {
            return Err(AiUrlError::UserInfoDisallowed);
        }
    }
    if raw.chars().any(char::is_whitespace) {
        return Err(AiUrlError::ControlOrWhitespaceChar);
    }

    // Reject ambiguous or malformed percent encodings (%2f, %5c, %00, %2e, non-hex).
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return Err(AiUrlError::AmbiguousPercentEncoding);
            }
            let hi = hex_val(bytes[i + 1]);
            let lo = hex_val(bytes[i + 2]);
            let decoded = (hi << 4) | lo;
            if decoded == 0x00
                || decoded == b'/'
                || decoded == b'\\'
                || decoded == b'.'
                || decoded <= 0x1F
                || decoded == 0x7F
            {
                return Err(AiUrlError::AmbiguousPercentEncoding);
            }
            i += 3;
        } else {
            i += 1;
        }
    }

    // Reject raw `..` or `.` path segments before parse normalizes them.
    if let Some(scheme_end) = raw.find("://") {
        let after_scheme = &raw[scheme_end + 3..];
        if let Some(path_start) = after_scheme.find('/') {
            let raw_path = &after_scheme[path_start..];
            for seg in raw_path.split('/') {
                if seg == ".." || seg == "." {
                    return Err(AiUrlError::ParentDirSegmentDisallowed);
                }
            }
        }
    }

    let parsed = Url::parse(raw).map_err(|e| AiUrlError::ParseFailed(e.to_string()))?;

    let scheme = match parsed.scheme() {
        "http" => AiScheme::Http,
        "https" => AiScheme::Https,
        other => return Err(AiUrlError::UnsupportedScheme(other.to_owned())),
    };

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AiUrlError::UserInfoDisallowed);
    }
    if parsed.query().is_some() {
        return Err(AiUrlError::QueryDisallowed);
    }
    if parsed.fragment().is_some() {
        return Err(AiUrlError::FragmentDisallowed);
    }

    let Some(host_parsed) = parsed.host() else {
        return Err(AiUrlError::MissingHost);
    };
    let (host, authority_host) = match host_parsed {
        url::Host::Domain(d) => {
            if d.is_empty() {
                return Err(AiUrlError::MissingHost);
            }
            if d.ends_with('.') {
                return Err(AiUrlError::TrailingDotHost);
            }
            let lower = d.to_ascii_lowercase();
            (lower.clone(), lower)
        }
        url::Host::Ipv4(ip) => {
            let s = ip.to_string();
            (s.clone(), s)
        }
        url::Host::Ipv6(ip) => {
            let s = ip.to_string();
            (s.clone(), format!("[{s}]"))
        }
    };

    let Some(port) = parsed.port_or_known_default() else {
        return Err(AiUrlError::InvalidPort);
    };
    if port == 0 {
        return Err(AiUrlError::InvalidPort);
    }

    let trimmed_path = parsed.path().trim_end_matches('/');
    for seg in trimmed_path.split('/') {
        if seg == ".." || seg == "." {
            return Err(AiUrlError::ParentDirSegmentDisallowed);
        }
    }
    if trimmed_path.contains("//") {
        return Err(AiUrlError::ParentDirSegmentDisallowed);
    }

    // Normalize empty base path to "/v1" so OpenAI-compatible endpoints are uniquely anchored.
    let base_path = if trimmed_path.is_empty() {
        "/v1".to_owned()
    } else {
        trimmed_path.to_owned()
    };

    let canonical_base = if port == scheme.default_port() {
        format!("{}://{}{}", scheme.as_str(), authority_host, base_path)
    } else {
        format!(
            "{}://{}:{}{}",
            scheme.as_str(),
            authority_host,
            port,
            base_path
        )
    };

    if canonical_base.len() > AI_MAX_BASE_URL_BYTES {
        return Err(AiUrlError::TooLong {
            len: canonical_base.len(),
            max: AI_MAX_BASE_URL_BYTES,
        });
    }

    Ok(NormalizedBaseUrl {
        scheme,
        host,
        authority_host,
        port,
        base_path,
        canonical_base,
    })
}

fn hex_val(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

/// Finite, bounded timeouts for AI requests (`phase-8-5-runtime.md` §3).
/// Unlimited timeouts are structurally impossible.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AiTimeouts {
    connect_secs: u64,
    first_byte_secs: u64,
    idle_chunk_secs: u64,
    total_secs: u64,
}

impl Default for AiTimeouts {
    fn default() -> Self {
        Self {
            connect_secs: AI_CONNECT_TIMEOUT_DEFAULT_SECS,
            first_byte_secs: AI_FIRST_BYTE_TIMEOUT_DEFAULT_SECS,
            idle_chunk_secs: AI_IDLE_CHUNK_TIMEOUT_DEFAULT_SECS,
            total_secs: AI_TOTAL_TIMEOUT_DEFAULT_SECS,
        }
    }
}

impl AiTimeouts {
    pub fn clamped(
        connect_secs: u64,
        first_byte_secs: u64,
        idle_chunk_secs: u64,
        total_secs: u64,
    ) -> Self {
        let total = total_secs.clamp(AI_TOTAL_TIMEOUT_MIN_SECS, AI_TOTAL_TIMEOUT_MAX_SECS);
        let connect = connect_secs
            .clamp(AI_CONNECT_TIMEOUT_MIN_SECS, AI_CONNECT_TIMEOUT_MAX_SECS)
            .min(total);
        let first_byte = first_byte_secs
            .clamp(
                AI_FIRST_BYTE_TIMEOUT_MIN_SECS,
                AI_FIRST_BYTE_TIMEOUT_MAX_SECS,
            )
            .min(total);
        let idle_chunk = idle_chunk_secs
            .clamp(
                AI_IDLE_CHUNK_TIMEOUT_MIN_SECS,
                AI_IDLE_CHUNK_TIMEOUT_MAX_SECS,
            )
            .min(total);
        Self {
            connect_secs: connect,
            first_byte_secs: first_byte,
            idle_chunk_secs: idle_chunk,
            total_secs: total,
        }
    }

    pub const fn connect_timeout(&self) -> Duration {
        Duration::from_secs(self.connect_secs)
    }

    pub const fn first_byte_timeout(&self) -> Duration {
        Duration::from_secs(self.first_byte_secs)
    }

    pub const fn idle_chunk_timeout(&self) -> Duration {
        Duration::from_secs(self.idle_chunk_secs)
    }

    pub const fn total_timeout(&self) -> Duration {
        Duration::from_secs(self.total_secs)
    }

    pub const fn queue_timeout(&self) -> Duration {
        Duration::from_secs(AI_QUEUE_TIMEOUT_FIXED_SECS)
    }

    pub const fn connect_secs(&self) -> u64 {
        self.connect_secs
    }

    pub const fn first_byte_secs(&self) -> u64 {
        self.first_byte_secs
    }

    pub const fn idle_chunk_secs(&self) -> u64 {
        self.idle_chunk_secs
    }

    pub const fn total_secs(&self) -> u64 {
        self.total_secs
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AiProfileError {
    InvalidId,
    /// The system gave no random data for a new id.
    NoRandomId,
    InvalidName,
    InvalidModel,
    InvalidUrl(AiUrlError),
    TooManyProfiles {
        max: usize,
    },
    DuplicateProfileId(String),
}

impl fmt::Display for AiProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidId => write!(f, "invalid AI profile id"),
            Self::NoRandomId => write!(f, "no random data for a new AI profile id"),
            Self::InvalidName => write!(f, "invalid AI profile name"),
            Self::InvalidModel => write!(f, "invalid AI model name"),
            Self::InvalidUrl(e) => write!(f, "invalid AI base_url: {e}"),
            Self::TooManyProfiles { max } => write!(f, "AI profile limit exceeded (max {max})"),
            Self::DuplicateProfileId(id) => write!(f, "duplicate AI profile id '{id}'"),
        }
    }
}

impl std::error::Error for AiProfileError {}

/// Single OpenAI-compatible AI connection profile (never holds API keys).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AiConnectionProfile {
    pub id: String,
    pub name: String,
    pub base_url: NormalizedBaseUrl,
    pub model: String,
    pub use_auth: bool,
    pub stream: bool,
    pub timeouts: AiTimeouts,
    pub max_input_bytes: usize,
    pub max_output_bytes: usize,
}

impl AiConnectionProfile {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        raw_base_url: &str,
        model: impl Into<String>,
        use_auth: bool,
    ) -> Result<Self, AiProfileError> {
        let id = id.into();
        let name = name.into();
        let model = model.into();
        validate_profile_id(&id)?;
        validate_profile_name(&name)?;
        validate_model_name(&model)?;
        let base_url =
            validate_and_normalize_base_url(raw_base_url).map_err(AiProfileError::InvalidUrl)?;
        Ok(Self {
            id,
            name,
            base_url,
            model,
            use_auth,
            stream: true,
            timeouts: AiTimeouts::default(),
            max_input_bytes: AI_MAX_INPUT_BYTES,
            max_output_bytes: AI_MAX_OUTPUT_BYTES,
        })
    }

    pub fn with_timeouts(mut self, timeouts: AiTimeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    pub fn with_stream(mut self, stream: bool) -> Self {
        self.stream = stream;
        self
    }

    pub fn with_limits(mut self, max_input_bytes: usize, max_output_bytes: usize) -> Self {
        self.max_input_bytes = max_input_bytes.clamp(1, AI_MAX_INPUT_BYTES);
        self.max_output_bytes = max_output_bytes.clamp(1, AI_MAX_OUTPUT_BYTES);
        self
    }

    /// Approximate owned snapshot size for capacity accounting (`phase-8-5-runtime.md` #4).
    pub fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.id.capacity())
            .saturating_add(self.name.capacity())
            .saturating_add(self.base_url.canonical_base().len())
            .saturating_add(self.base_url.host().len())
            .saturating_add(self.base_url.base_path().len())
            .saturating_add(self.model.capacity())
    }
}

/// The id of a new profile: 128 random bits. API keys are stored under the profile's id, outside
/// the settings, so a key can outlive its profile (lost settings, a store that refuses to
/// delete). An id is therefore never used a second time, and the store is not asked: it may be
/// unavailable, and reading it can prompt. Without random data no profile is made.
pub fn new_profile_id() -> Result<String, AiProfileError> {
    let mut id = [0u8; 16];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut id)
        .map_err(|_| AiProfileError::NoRandomId)?;
    Ok(format!("p-{:032x}", u128::from_be_bytes(id)))
}

pub fn validate_profile_id(id: &str) -> Result<(), AiProfileError> {
    if id.is_empty()
        || id.len() > AI_MAX_PROFILE_ID_BYTES
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(AiProfileError::InvalidId);
    }
    Ok(())
}

pub fn validate_profile_name(name: &str) -> Result<(), AiProfileError> {
    if name.is_empty()
        || name.len() > AI_MAX_PROFILE_NAME_BYTES
        || name.bytes().any(|b| b < 0x20 || b == 0x7F)
    {
        return Err(AiProfileError::InvalidName);
    }
    Ok(())
}

pub fn validate_model_name(model: &str) -> Result<(), AiProfileError> {
    if model.len() > AI_MAX_MODEL_NAME_BYTES || model.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(AiProfileError::InvalidModel);
    }
    Ok(())
}

/// Top-level AI settings. Default is strictly OFF (`enabled == false`) with zero profiles.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AiSettings {
    pub enabled: bool,
    pub active_profile_id: Option<String>,
    pub profiles: Vec<AiConnectionProfile>,
}

impl AiSettings {
    pub fn new_disabled() -> Self {
        Self::default()
    }

    pub fn add_profile(&mut self, profile: AiConnectionProfile) -> Result<(), AiProfileError> {
        if self.profiles.len() >= AI_MAX_PROFILES {
            return Err(AiProfileError::TooManyProfiles {
                max: AI_MAX_PROFILES,
            });
        }
        if self.profiles.iter().any(|p| p.id == profile.id) {
            return Err(AiProfileError::DuplicateProfileId(profile.id));
        }
        self.profiles.push(profile);
        Ok(())
    }

    /// Removes a profile and selects the first one left. The key goes first: when the store
    /// refuses, nothing changes, and the key stays reachable through its profile.
    pub fn remove_profile(
        &mut self,
        id: &str,
        store: &dyn CredentialStore,
    ) -> Result<(), CredentialError> {
        store.delete_secret(id)?;
        self.profiles.retain(|p| p.id != id);
        self.active_profile_id = self.profiles.first().map(|p| p.id.clone());
        Ok(())
    }

    /// Adds a profile for a server on this computer, without authentication, and selects it.
    pub fn add_local_profile(&mut self, name: &str) -> Result<(), AiProfileError> {
        let mut number = 1usize;
        while self
            .profiles
            .iter()
            .any(|p| p.name == format!("{name} {number}"))
        {
            number += 1;
        }
        let id = new_profile_id()?;
        self.add_profile(AiConnectionProfile::new(
            id.clone(),
            format!("{name} {number}"),
            "http://127.0.0.1:11434/v1",
            "llama3.2",
            false,
        )?)?;
        self.active_profile_id = Some(id);
        Ok(())
    }

    pub fn active_profile(&self) -> Option<&AiConnectionProfile> {
        let id = self.active_profile_id.as_deref()?;
        self.profiles.iter().find(|p| p.id == id)
    }

    /// Loads AI settings from an existing flat `SettingsLayer`.
    /// Missing AI keys always resolve to `enabled = false` (AI OFF).
    /// Malformed profiles are skipped fail-closed without failing legacy settings loads.
    /// Secrets / API keys are never read from `SettingsLayer`.
    pub fn from_settings_layer(layer: &SettingsLayer) -> Self {
        let entries = layer.entries();
        let enabled = entries.get(AI_ENABLED_KEY).is_some_and(|v| v == "true");
        let active_profile_id = entries
            .get(AI_ACTIVE_PROFILE_KEY)
            .filter(|v| !v.is_empty() && validate_profile_id(v).is_ok())
            .cloned();
        let count = entries
            .get(AI_PROFILE_COUNT_KEY)
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0)
            .min(AI_MAX_PROFILES);

        let mut settings = Self {
            enabled,
            active_profile_id,
            profiles: Vec::with_capacity(count),
        };

        for idx in 0..count {
            let prefix = format!("ai.profile_{idx}.");
            let Some(id) = entries.get(&format!("{prefix}id")) else {
                continue;
            };
            let Some(name) = entries.get(&format!("{prefix}name")) else {
                continue;
            };
            let Some(raw_url) = entries.get(&format!("{prefix}base_url")) else {
                continue;
            };
            let model = entries
                .get(&format!("{prefix}model"))
                .cloned()
                .unwrap_or_default();
            let use_auth = entries
                .get(&format!("{prefix}use_auth"))
                .is_some_and(|v| v == "true");
            let stream = entries
                .get(&format!("{prefix}stream"))
                .is_none_or(|v| v != "false");
            let connect_secs = entries
                .get(&format!("{prefix}connect_timeout_secs"))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(AI_CONNECT_TIMEOUT_DEFAULT_SECS);
            let first_byte_secs = entries
                .get(&format!("{prefix}first_byte_timeout_secs"))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(AI_FIRST_BYTE_TIMEOUT_DEFAULT_SECS);
            let idle_chunk_secs = entries
                .get(&format!("{prefix}idle_chunk_timeout_secs"))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(AI_IDLE_CHUNK_TIMEOUT_DEFAULT_SECS);
            let total_secs = entries
                .get(&format!("{prefix}total_timeout_secs"))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(AI_TOTAL_TIMEOUT_DEFAULT_SECS);
            let max_input = entries
                .get(&format!("{prefix}max_input_bytes"))
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(AI_MAX_INPUT_BYTES);
            let max_output = entries
                .get(&format!("{prefix}max_output_bytes"))
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(AI_MAX_OUTPUT_BYTES);

            if let Ok(profile) = AiConnectionProfile::new(id, name, raw_url, model, use_auth) {
                let profile = profile
                    .with_stream(stream)
                    .with_timeouts(AiTimeouts::clamped(
                        connect_secs,
                        first_byte_secs,
                        idle_chunk_secs,
                        total_secs,
                    ))
                    .with_limits(max_input, max_output);
                let _ = settings.add_profile(profile);
            }
        }

        if let Some(ref active) = settings.active_profile_id
            && !settings.profiles.iter().any(|p| &p.id == active)
        {
            settings.active_profile_id = None;
        }
        settings
    }

    /// Writes non-secret AI settings to a flat `SettingsLayer` (API keys are never written).
    pub fn write_to_settings_layer(&self, layer: &mut SettingsLayer) {
        let entries = layer.entries_mut();
        entries.retain(|k, _| !k.starts_with("ai."));
        entries.insert(
            AI_ENABLED_KEY.to_owned(),
            if self.enabled { "true" } else { "false" }.to_owned(),
        );
        if let Some(ref active) = self.active_profile_id {
            entries.insert(AI_ACTIVE_PROFILE_KEY.to_owned(), active.clone());
        }
        let count = self.profiles.len().min(AI_MAX_PROFILES);
        entries.insert(AI_PROFILE_COUNT_KEY.to_owned(), count.to_string());
        for (idx, p) in self.profiles.iter().take(AI_MAX_PROFILES).enumerate() {
            let prefix = format!("ai.profile_{idx}.");
            entries.insert(format!("{prefix}id"), p.id.clone());
            entries.insert(format!("{prefix}name"), p.name.clone());
            entries.insert(
                format!("{prefix}base_url"),
                p.base_url.canonical_base().to_owned(),
            );
            entries.insert(format!("{prefix}model"), p.model.clone());
            entries.insert(
                format!("{prefix}use_auth"),
                if p.use_auth { "true" } else { "false" }.to_owned(),
            );
            entries.insert(
                format!("{prefix}stream"),
                if p.stream { "true" } else { "false" }.to_owned(),
            );
            entries.insert(
                format!("{prefix}connect_timeout_secs"),
                p.timeouts.connect_secs().to_string(),
            );
            entries.insert(
                format!("{prefix}first_byte_timeout_secs"),
                p.timeouts.first_byte_secs().to_string(),
            );
            entries.insert(
                format!("{prefix}idle_chunk_timeout_secs"),
                p.timeouts.idle_chunk_secs().to_string(),
            );
            entries.insert(
                format!("{prefix}total_timeout_secs"),
                p.timeouts.total_secs().to_string(),
            );
            entries.insert(
                format!("{prefix}max_input_bytes"),
                p.max_input_bytes.to_string(),
            );
            entries.insert(
                format!("{prefix}max_output_bytes"),
                p.max_output_bytes.to_string(),
            );
        }
    }
}
