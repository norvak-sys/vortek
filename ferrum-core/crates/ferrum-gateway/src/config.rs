//! File + environment configuration. Secrets live in the platform key store
//! (or an env var for the key value); the TOML file names only the env var.

use std::{
    collections::HashSet,
    env, fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use serde::Deserialize;

use crate::voice_routing::VoiceRoutingConfig;
use crate::{
    error::ConfigError,
    jarvis::{IdentityMode, JarvisConfig},
    keys,
    provider::Provider,
    providers::{
        mock::{MockBehavior, MockProvider},
        nvidia::{self, NvidiaProvider},
        openai_compat::OpenAiCompatProvider,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutingMode {
    Local,
    Hybrid,
    Cloud,
}

impl RoutingMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "local" => Some(Self::Local),
            "hybrid" => Some(Self::Hybrid),
            "cloud" => Some(Self::Cloud),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Hybrid => "hybrid",
            Self::Cloud => "cloud",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutingConfig {
    pub mode: RoutingMode,
    pub cloud_opt_in: bool,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            mode: RoutingMode::Local,
            cloud_opt_in: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub bind: String,
    pub port: u16,
    pub max_request_bytes: usize,
    pub request_timeout: Duration,
    pub request_budget: Duration,
    pub audit_log: Option<PathBuf>,
    pub allowed_origin: String,
    pub token: String,
    pub providers: Vec<ProviderSpec>,
    pub default_model: Option<String>,
    pub provider_cooldown: Duration,
    pub slow_threshold: Duration,
    pub failure_threshold: u32,
    pub daily_token_limit: u64,
    pub daily_request_limit: u64,
    pub usage_file: Option<PathBuf>,
    pub approval_ttl: Duration,
    pub jarvis: JarvisConfig,
    pub routing: RoutingConfig,
    /// Extra opt-in for cloud routing of `/v1/jarvis/ask` (TOML only).
    pub voice_routing: VoiceRoutingConfig,
}

#[derive(Debug, Clone)]
pub enum ProviderSpec {
    Mock {
        name: String,
        model: String,
        behavior: MockBehavior,
        delay: Duration,
        timeout: Option<Duration>,
    },
    OpenAiCompatible {
        name: String,
        base_url: String,
        model: String,
        api_key: Option<String>,
        requires_key: bool,
        timeout: Duration,
    },
    /// Optional NVIDIA-hosted inference (NVIDIA NIM / API Catalog).
    NvidiaNim {
        name: String,
        base_url: String,
        model: String,
        api_key: Option<String>,
        requires_key: bool,
        timeout: Duration,
        enable_thinking: Option<bool>,
        max_tokens: Option<u32>,
    },
}

impl ProviderSpec {
    pub fn name(&self) -> &str {
        match self {
            Self::Mock { name, .. }
            | Self::OpenAiCompatible { name, .. }
            | Self::NvidiaNim { name, .. } => name,
        }
    }

    pub fn model(&self) -> &str {
        match self {
            Self::Mock { model, .. }
            | Self::OpenAiCompatible { model, .. }
            | Self::NvidiaNim { model, .. } => model,
        }
    }

    /// True when the provider is local (mock or a loopback OpenAI-compatible
    /// endpoint). NVIDIA NIM is always classified as cloud here.
    pub fn is_local(&self) -> bool {
        match self {
            Self::Mock { .. } => true,
            Self::OpenAiCompatible { base_url, .. } => is_loopback_url(base_url),
            Self::NvidiaNim { .. } => false,
        }
    }

    pub fn build(&self) -> Result<Arc<dyn Provider>, ConfigError> {
        match self {
            Self::Mock {
                name,
                model,
                behavior,
                delay,
                timeout,
            } => Ok(Arc::new(
                MockProvider::new(name.clone(), model.clone(), *behavior, *delay)
                    .with_timeout_hint(*timeout),
            )),
            Self::OpenAiCompatible {
                name,
                base_url,
                model,
                api_key,
                requires_key,
                timeout,
            } => OpenAiCompatProvider::new(
                name.clone(),
                base_url.clone(),
                model.clone(),
                api_key.clone(),
                *timeout,
            )
            .map(|provider| {
                Arc::new(provider.with_requires_key(*requires_key)) as Arc<dyn Provider>
            })
            .map_err(|error| ConfigError::Provider(error.to_string())),
            Self::NvidiaNim {
                name,
                base_url,
                model,
                api_key,
                requires_key,
                timeout,
                enable_thinking,
                max_tokens,
            } => {
                let base_url = validate_nvidia_base_url(name, base_url)?;
                if model.trim().is_empty() {
                    return Err(ConfigError::Invalid(format!(
                        "provider {name}: model must not be empty"
                    )));
                }
                if *max_tokens == Some(0) {
                    return Err(ConfigError::Invalid(format!(
                        "provider {name}: max_tokens must be greater than zero"
                    )));
                }
                NvidiaProvider::new(
                    name.clone(),
                    base_url,
                    model.trim().to_string(),
                    api_key.clone(),
                    *timeout,
                )
                .map(|provider| {
                    Arc::new(
                        provider
                            .with_requires_key(*requires_key)
                            .with_request_options(*enable_thinking, *max_tokens),
                    ) as Arc<dyn Provider>
                })
                .map_err(|error| ConfigError::Provider(error.to_string()))
            }
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let raw = fs::read_to_string(path)?;
        let file: FileConfig = toml::from_str(&raw)?;

        let mut bind = file.server.bind;
        if let Ok(value) = env::var("FERRUM_GATEWAY_BIND") {
            if !value.trim().is_empty() {
                bind = value;
            }
        }

        let mut port = file.server.port;
        if let Ok(value) = env::var("FERRUM_GATEWAY_PORT") {
            if let Ok(parsed) = value.parse::<u16>() {
                port = parsed;
            }
        }

        let mut max_request_bytes = file.server.max_request_bytes;
        if let Ok(value) = env::var("FERRUM_GATEWAY_MAX_REQUEST_BYTES") {
            if let Ok(parsed) = value.parse::<usize>() {
                max_request_bytes = parsed;
            }
        }

        let mut request_timeout_ms = file.server.request_timeout_ms;
        if let Ok(value) = env::var("FERRUM_GATEWAY_TIMEOUT_MS") {
            if let Ok(parsed) = value.parse::<u64>() {
                request_timeout_ms = parsed;
            }
        }

        let mut request_budget_ms = file.server.request_budget_ms;
        if let Ok(value) = env::var("FERRUM_GATEWAY_REQUEST_BUDGET_MS") {
            if let Ok(parsed) = value.parse::<u64>() {
                request_budget_ms = parsed;
            }
        }

        let mut audit_log = file.server.audit_log;
        if let Ok(value) = env::var("FERRUM_GATEWAY_AUDIT_LOG") {
            audit_log = value;
        }

        let mut allowed_origin = file.server.allowed_origin;
        if let Ok(value) = env::var("FERRUM_GATEWAY_ALLOWED_ORIGIN") {
            if !value.trim().is_empty() {
                allowed_origin = value;
            }
        }

        let mut provider_cooldown_ms = file.server.provider_cooldown_ms;
        if let Ok(value) = env::var("FERRUM_GATEWAY_PROVIDER_COOLDOWN_MS") {
            if let Ok(parsed) = value.parse::<u64>() {
                provider_cooldown_ms = parsed;
            }
        }

        let mut slow_threshold_ms = file.server.slow_threshold_ms;
        if let Ok(value) = env::var("FERRUM_GATEWAY_SLOW_THRESHOLD_MS") {
            if let Ok(parsed) = value.parse::<u64>() {
                slow_threshold_ms = parsed;
            }
        }

        let mut failure_threshold = file.server.circuit_failure_threshold;
        if let Ok(value) = env::var("FERRUM_GATEWAY_FAILURE_THRESHOLD") {
            if let Ok(parsed) = value.parse::<u32>() {
                failure_threshold = parsed;
            }
        }

        let mut daily_token_limit = file.server.daily_token_limit;
        if let Ok(value) = env::var("FERRUM_GATEWAY_DAILY_TOKEN_LIMIT") {
            if let Ok(parsed) = value.parse::<u64>() {
                daily_token_limit = parsed;
            }
        }

        let mut daily_request_limit = file.server.daily_request_limit;
        if let Ok(value) = env::var("FERRUM_GATEWAY_DAILY_REQUEST_LIMIT") {
            if let Ok(parsed) = value.parse::<u64>() {
                daily_request_limit = parsed;
            }
        }

        let mut usage_file = file.server.usage_file;
        if let Ok(value) = env::var("FERRUM_GATEWAY_USAGE_FILE") {
            if !value.trim().is_empty() {
                usage_file = value;
            }
        }

        let mut approval_ttl_ms = file.server.approval_ttl_ms;
        if let Ok(value) = env::var("FERRUM_GATEWAY_APPROVAL_TTL_MS") {
            if let Ok(parsed) = value.parse::<u64>() {
                approval_ttl_ms = parsed;
            }
        }

        let mut routing_mode = RoutingMode::parse(&file.routing.mode).ok_or_else(|| {
            ConfigError::Invalid(format!(
                "routing.mode must be local, hybrid or cloud, got {:?}",
                file.routing.mode
            ))
        })?;
        if let Ok(value) = env::var("FERRUM_ROUTING_MODE") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                routing_mode = RoutingMode::parse(trimmed).ok_or_else(|| {
                    ConfigError::Invalid(format!(
                        "FERRUM_ROUTING_MODE must be local, hybrid or cloud, got {trimmed:?}"
                    ))
                })?;
            }
        }
        let mut cloud_opt_in = file.routing.cloud_opt_in;
        if let Ok(value) = env::var("FERRUM_ROUTING_CLOUD_OPT_IN") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                cloud_opt_in = parse_bool_flag(trimmed).ok_or_else(|| {
                    ConfigError::Invalid(format!(
                        "FERRUM_ROUTING_CLOUD_OPT_IN must be true or false, got {trimmed:?}"
                    ))
                })?;
            }
        }
        let routing = RoutingConfig {
            mode: routing_mode,
            cloud_opt_in,
        };

        let token = env::var(&file.auth.token_env).unwrap_or_default();
        let providers = file
            .providers
            .iter()
            .map(ProviderFile::to_spec)
            .collect::<Result<Vec<_>, _>>()?;

        let mut jarvis_enabled = file.jarvis.enabled;
        let mut jarvis_binary = file.jarvis.binary.trim().to_string();
        let mut jarvis_personal = file.jarvis.personal;
        let mut jarvis_allow_fcc = file.jarvis.allow_fcc;
        let mut jarvis_identity_mode = file.jarvis.identity_mode.clone();
        if let Ok(value) = env::var("FERRUM_JARVIS_BIN") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                jarvis_binary = trimmed.to_string();
                jarvis_enabled = true;
            }
        }
        if let Ok(value) = env::var("FERRUM_JARVIS_ENABLED") {
            match value.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "on" | "yes" => jarvis_enabled = true,
                "0" | "false" | "off" | "no" => jarvis_enabled = false,
                _ => {}
            }
        }
        if matches!(
            env::var("FERRUM_JARVIS_PERSONAL")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "on" | "yes"
        ) {
            jarvis_personal = true;
        }
        if matches!(
            env::var("FERRUM_JARVIS_ALLOW_FCC")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "on" | "yes"
        ) {
            jarvis_allow_fcc = true;
        }
        if jarvis_allow_fcc {
            return Err(ConfigError::Invalid(
                "[jarvis] allow_fcc / FERRUM_JARVIS_ALLOW_FCC: the legacy online path is not part of this build".to_string(),
            ));
        }
        if let Ok(value) = env::var("FERRUM_JARVIS_IDENTITY_MODE") {
            if !value.trim().is_empty() {
                jarvis_identity_mode = value.trim().to_string();
            }
        }
        let identity_mode = if jarvis_identity_mode.trim().is_empty() {
            IdentityMode::Legacy
        } else {
            IdentityMode::parse(&jarvis_identity_mode).ok_or_else(|| {
                ConfigError::Invalid(format!(
                    "[jarvis] identity_mode must be strict or legacy, got {:?}",
                    jarvis_identity_mode
                ))
            })?
        };
        let jarvis = JarvisConfig {
            enabled: jarvis_enabled,
            binary: if jarvis_binary.is_empty() {
                None
            } else {
                Some(expand_home(&jarvis_binary))
            },
            personal: jarvis_personal,
            allow_fcc: jarvis_allow_fcc,
            identity_mode,
        };

        let config = Self {
            bind,
            port,
            max_request_bytes,
            request_timeout: Duration::from_millis(request_timeout_ms),
            request_budget: Duration::from_millis(request_budget_ms),
            audit_log: if audit_log.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(audit_log))
            },
            allowed_origin,
            token,
            providers,
            default_model: file
                .server
                .default_model
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
            provider_cooldown: Duration::from_millis(provider_cooldown_ms),
            slow_threshold: Duration::from_millis(slow_threshold_ms),
            failure_threshold,
            daily_token_limit,
            daily_request_limit,
            usage_file: if usage_file.trim().is_empty() {
                Some(keys::default_usage_file())
            } else {
                Some(expand_home(usage_file.trim()))
            },
            approval_ttl: Duration::from_millis(approval_ttl_ms),
            jarvis,
            routing,
            voice_routing: VoiceRoutingConfig {
                cloud_opt_in: file.voice_routing.cloud_opt_in,
                cloud_context_pairs: file
                    .voice_routing
                    .cloud_context_pairs
                    .unwrap_or_else(|| VoiceRoutingConfig::default().cloud_context_pairs),
                start_mode: match file.voice_routing.start_mode.as_deref() {
                    None => None,
                    Some("local") => Some(RoutingMode::Local),
                    Some("hybrid") => Some(RoutingMode::Hybrid),
                    Some("cloud") => Some(RoutingMode::Cloud),
                    Some(other) => {
                        return Err(ConfigError::Invalid(format!(
                            "voice_routing.start_mode must be local, hybrid or cloud, got {other}"
                        )))
                    }
                },
                // Environment only, set by `main`: never read from a file.
                consent_at_start: false,
            },
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.bind != "127.0.0.1" {
            return Err(ConfigError::NonLoopback(self.bind.clone()));
        }
        if self.token.trim().is_empty() {
            return Err(ConfigError::MissingToken(
                "FERRUM_GATEWAY_TOKEN".to_string(),
            ));
        }
        if !is_loopback_origin(&self.allowed_origin) {
            return Err(ConfigError::Invalid(format!(
                "allowed_origin must be a local http origin, got {:?}",
                self.allowed_origin
            )));
        }
        if self.max_request_bytes == 0 {
            return Err(ConfigError::Invalid(
                "max_request_bytes must be greater than zero".to_string(),
            ));
        }
        if self.request_timeout.is_zero() {
            return Err(ConfigError::Invalid(
                "request_timeout_ms must be greater than zero".to_string(),
            ));
        }
        if self.request_budget.is_zero() {
            return Err(ConfigError::Invalid(
                "request_budget_ms must be greater than zero".to_string(),
            ));
        }
        if self.provider_cooldown.is_zero() {
            return Err(ConfigError::Invalid(
                "provider_cooldown_ms must be greater than zero".to_string(),
            ));
        }
        if self.slow_threshold.is_zero() {
            return Err(ConfigError::Invalid(
                "slow_threshold_ms must be greater than zero".to_string(),
            ));
        }
        if self.failure_threshold == 0 {
            return Err(ConfigError::Invalid(
                "circuit_failure_threshold must be greater than zero".to_string(),
            ));
        }
        if self.approval_ttl.is_zero() {
            return Err(ConfigError::Invalid(
                "approval_ttl_ms must be greater than zero".to_string(),
            ));
        }
        if self.routing.mode != RoutingMode::Local && !self.routing.cloud_opt_in {
            return Err(ConfigError::Invalid(format!(
                "routing.cloud_opt_in = true is required when routing.mode = {}",
                self.routing.mode.as_str()
            )));
        }
        if self.providers.is_empty() {
            return Err(ConfigError::Invalid(
                "at least one provider is required".to_string(),
            ));
        }
        let mut names = HashSet::new();
        for provider in &self.providers {
            if provider.name().trim().is_empty() {
                return Err(ConfigError::Invalid(
                    "provider name must not be empty".to_string(),
                ));
            }
            if !names.insert(provider.name().to_string()) {
                return Err(ConfigError::Invalid(format!(
                    "duplicate provider name: {}",
                    provider.name()
                )));
            }
        }
        Ok(())
    }

    /// The configured default model, or the first provider's model. A
    /// configured name that matches no provider falls back to the first one.
    pub fn default_model(&self) -> String {
        if let Some(configured) = &self.default_model {
            if self
                .providers
                .iter()
                .any(|provider| provider.model() == configured)
            {
                return configured.clone();
            }
        }
        self.providers
            .first()
            .map(|provider| provider.model().to_string())
            .unwrap_or_else(|| "ferrum-mock-1".to_string())
    }

    pub fn missing_key_providers(&self) -> Vec<String> {
        self.providers
            .iter()
            .filter_map(|provider| match provider {
                ProviderSpec::OpenAiCompatible {
                    name,
                    requires_key,
                    api_key,
                    ..
                } if *requires_key && api_key.is_none() => Some(name.clone()),
                ProviderSpec::NvidiaNim {
                    name,
                    requires_key,
                    api_key,
                    ..
                } if *requires_key && api_key.is_none() => Some(name.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn has_mock_provider(&self) -> bool {
        self.providers
            .iter()
            .any(|provider| matches!(provider, ProviderSpec::Mock { .. }))
    }

    pub fn for_test(
        token: &str,
        providers: Vec<ProviderSpec>,
        max_request_bytes: usize,
        timeout: Duration,
    ) -> Self {
        Self {
            bind: "127.0.0.1".to_string(),
            port: 0,
            max_request_bytes,
            request_timeout: timeout,
            request_budget: Duration::from_secs(30),
            audit_log: None,
            allowed_origin: "http://127.0.0.1:3000".to_string(),
            token: token.to_string(),
            providers,
            default_model: None,
            provider_cooldown: Duration::from_secs(60),
            slow_threshold: Duration::from_secs(1),
            failure_threshold: 3,
            daily_token_limit: u64::MAX,
            daily_request_limit: u64::MAX,
            usage_file: None,
            approval_ttl: Duration::from_secs(30),
            jarvis: JarvisConfig::default(),
            routing: RoutingConfig::default(),
            voice_routing: VoiceRoutingConfig::default(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct FileConfig {
    server: ServerFile,
    #[serde(default)]
    auth: AuthFile,
    #[serde(default)]
    routing: RoutingFile,
    #[serde(default)]
    voice_routing: VoiceRoutingFile,
    #[serde(default)]
    providers: Vec<ProviderFile>,
    #[serde(default)]
    jarvis: JarvisFile,
}

#[derive(Debug, Default, Deserialize)]
struct JarvisFile {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    binary: String,
    #[serde(default)]
    personal: bool,
    #[serde(default)]
    allow_fcc: bool,
    #[serde(default)]
    identity_mode: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct VoiceRoutingFile {
    #[serde(default)]
    cloud_opt_in: bool,
    #[serde(default)]
    cloud_context_pairs: Option<usize>,
    #[serde(default)]
    start_mode: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RoutingFile {
    #[serde(default = "default_routing_mode")]
    mode: String,
    #[serde(default)]
    cloud_opt_in: bool,
}

impl Default for RoutingFile {
    fn default() -> Self {
        Self {
            mode: default_routing_mode(),
            cloud_opt_in: false,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ServerFile {
    #[serde(default = "default_bind")]
    bind: String,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default = "default_max_request_bytes")]
    max_request_bytes: usize,
    #[serde(default = "default_timeout_ms")]
    request_timeout_ms: u64,
    #[serde(default = "default_request_budget_ms")]
    request_budget_ms: u64,
    #[serde(default = "default_audit_log")]
    audit_log: String,
    #[serde(default = "default_allowed_origin")]
    allowed_origin: String,
    #[serde(default)]
    default_model: Option<String>,
    #[serde(default = "default_provider_cooldown_ms")]
    provider_cooldown_ms: u64,
    #[serde(default = "default_slow_threshold_ms")]
    slow_threshold_ms: u64,
    #[serde(default = "default_failure_threshold")]
    circuit_failure_threshold: u32,
    #[serde(default = "default_daily_token_limit")]
    daily_token_limit: u64,
    #[serde(default = "default_daily_request_limit")]
    daily_request_limit: u64,
    #[serde(default)]
    usage_file: String,
    #[serde(default = "default_approval_ttl_ms")]
    approval_ttl_ms: u64,
}

#[derive(Debug, Default, Deserialize)]
struct AuthFile {
    #[serde(default = "default_token_env")]
    token_env: String,
}

#[derive(Debug, Deserialize)]
struct ProviderFile {
    name: String,
    kind: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    model_env: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    enable_thinking: Option<bool>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    behavior: Option<String>,
    #[serde(default)]
    delay_ms: Option<u64>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

impl ProviderFile {
    fn to_spec(&self) -> Result<ProviderSpec, ConfigError> {
        let name = self.name.trim().to_string();
        if name.is_empty() {
            return Err(ConfigError::Invalid(
                "provider name must not be empty".to_string(),
            ));
        }
        let model = self
            .model
            .clone()
            .unwrap_or_else(|| "ferrum-mock-1".to_string());
        match self.kind.trim().to_ascii_lowercase().as_str() {
            "mock" => {
                let behavior = MockBehavior::parse(
                    self.behavior.as_deref().unwrap_or("success"),
                )
                .ok_or_else(|| {
                    ConfigError::Invalid(format!(
                        "provider {name}: behavior must be success, error or timeout"
                    ))
                })?;
                Ok(ProviderSpec::Mock {
                    name,
                    model,
                    behavior,
                    delay: Duration::from_millis(self.delay_ms.unwrap_or(0)),
                    timeout: self.timeout_ms.map(Duration::from_millis),
                })
            }
            "openai_compatible" | "openai-compatible" => {
                let base_url = self.base_url.clone().ok_or_else(|| {
                    ConfigError::Invalid(format!(
                        "provider {name}: base_url is required for openai_compatible"
                    ))
                })?;
                let api_key_env = self
                    .api_key_env
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                let requires_key = api_key_env.is_some();
                let env_key = api_key_env
                    .and_then(|key| env::var(key).ok())
                    .filter(|value| !value.trim().is_empty());
                let stored_key = if env_key.is_none() {
                    keys::system_store()
                        .ok()
                        .and_then(|store| store.get(&name).ok().flatten())
                        .filter(|value| !value.trim().is_empty())
                } else {
                    None
                };
                let api_key = env_key.or(stored_key);
                Ok(ProviderSpec::OpenAiCompatible {
                    name,
                    base_url,
                    model,
                    api_key,
                    requires_key,
                    timeout: Duration::from_millis(self.timeout_ms.unwrap_or(30_000)),
                })
            }
            "nvidia" | "nvidia_nim" | "nvidia-nim" => {
                let env_model = self
                    .model_env
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .and_then(|key| env::var(key).ok())
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty());
                let model = env_model
                    .or_else(|| {
                        self.model
                            .as_deref()
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string)
                    })
                    .ok_or_else(|| {
                        ConfigError::Invalid(format!(
                            "provider {name}: model or model_env is required for nvidia_nim"
                        ))
                    })?;
                if self.max_tokens == Some(0) {
                    return Err(ConfigError::Invalid(format!(
                        "provider {name}: max_tokens must be greater than zero"
                    )));
                }
                let base_url = self
                    .base_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(nvidia::DEFAULT_BASE_URL);
                let base_url = validate_nvidia_base_url(&name, base_url)?;
                let api_key_env = self
                    .api_key_env
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(nvidia::DEFAULT_API_KEY_ENV);
                let env_key = env::var(api_key_env)
                    .ok()
                    .filter(|value| !value.trim().is_empty());
                let stored_key = if env_key.is_none() {
                    keys::system_store()
                        .ok()
                        .and_then(|store| store.get(&name).ok().flatten())
                        .filter(|value| !value.trim().is_empty())
                } else {
                    None
                };
                let api_key = env_key.or(stored_key);
                Ok(ProviderSpec::NvidiaNim {
                    name,
                    base_url,
                    model,
                    api_key,
                    requires_key: true,
                    timeout: Duration::from_millis(self.timeout_ms.unwrap_or(60_000)),
                    enable_thinking: self.enable_thinking,
                    max_tokens: self.max_tokens,
                })
            }
            other => Err(ConfigError::Invalid(format!(
                "provider {name}: unsupported kind {other:?}"
            ))),
        }
    }
}

fn expand_home(value: &str) -> PathBuf {
    if value == "~" {
        if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
            return PathBuf::from(home);
        }
    }
    if let Some(rest) = value.strip_prefix("~/").or_else(|| value.strip_prefix("~\\")) {
        if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(value)
}

fn default_routing_mode() -> String {
    "local".to_string()
}

fn parse_bool_flag(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn is_loopback_url(value: &str) -> bool {
    reqwest::Url::parse(value.trim())
        .ok()
        .and_then(|url| url.host_str().map(is_loopback_host))
        .unwrap_or(false)
}

fn default_bind() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    8787
}

fn default_max_request_bytes() -> usize {
    1_048_576
}

fn default_timeout_ms() -> u64 {
    30_000
}

fn default_request_budget_ms() -> u64 {
    30_000
}

fn default_audit_log() -> String {
    "logs/ferrum-audit.jsonl".to_string()
}

fn default_allowed_origin() -> String {
    "http://127.0.0.1:3000".to_string()
}

fn default_provider_cooldown_ms() -> u64 {
    60_000
}

fn default_slow_threshold_ms() -> u64 {
    1_000
}

fn default_failure_threshold() -> u32 {
    3
}

fn default_daily_token_limit() -> u64 {
    100_000
}

fn default_daily_request_limit() -> u64 {
    1_000
}

fn default_approval_ttl_ms() -> u64 {
    30_000
}

/// Validate an NVIDIA NIM base URL. The URL must end with `/v1`, must not
/// carry credentials, a query or a fragment, and must use HTTPS unless it
/// points at loopback (self-hosted NIM during development).
fn validate_nvidia_base_url(name: &str, value: &str) -> Result<String, ConfigError> {
    let trimmed = value.trim().trim_end_matches('/');
    let url = reqwest::Url::parse(trimmed).map_err(|error| {
        ConfigError::Invalid(format!("provider {name}: invalid base_url: {error}"))
    })?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ConfigError::Invalid(format!(
            "provider {name}: base_url must not contain credentials"
        )));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ConfigError::Invalid(format!(
            "provider {name}: base_url must not contain a query or fragment"
        )));
    }
    let host = url.host_str().ok_or_else(|| {
        ConfigError::Invalid(format!("provider {name}: base_url needs a host"))
    })?;
    match url.scheme() {
        "https" => {}
        "http" if is_loopback_host(host) => {}
        _ => {
            return Err(ConfigError::Invalid(format!(
                "provider {name}: base_url must use https (http is allowed only for localhost self-hosted NIM)"
            )))
        }
    }
    let path = url.path().trim_end_matches('/');
    if !path.ends_with("/v1") {
        return Err(ConfigError::Invalid(format!(
            "provider {name}: base_url must end with /v1, got {:?}",
            url.path()
        )));
    }
    Ok(trimmed.to_string())
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}


fn is_loopback_origin(value: &str) -> bool {
    let value = value.trim();
    value.starts_with("http://127.0.0.1:")
        || value == "http://127.0.0.1"
        || value.starts_with("http://localhost:")
        || value == "http://localhost"
}

fn default_token_env() -> String {
    "FERRUM_GATEWAY_TOKEN".to_string()
}
