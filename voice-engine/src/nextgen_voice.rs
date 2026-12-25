//! V06A – austauschbare Voice-Provider-Architektur (Prototyp).
//!
//! Dieses Modul beschreibt die Zielarchitektur für lokale und optionale
//! Online-TTS-Provider. Es ist bewusst **nicht** in den produktiven
//! Evolution-Gateway oder den bestehenden V05B-AudioTransport verdrahtet.
//!
//! Kernpunkte:
//! - Provider sind austauschbare Deskriptoren mit Stimmenprofilen.
//! - Jede Online-Übertragung ist durch ein Privacy-Gate blockiert, solange
//!   Inhalte nicht `Public` sind, keine ausdrückliche Online-Freigabe vorliegt,
//!   der Offline-Modus aktiv ist oder die Nutzungsbedingungen nicht geklärt sind.
//! - Fallback erfolgt vor dem ersten Audio-Chunk; lokale Provider sind der
//!   Standard-Fallback. Online-Provider werden nie automatisch gewählt.
//! - Ein ResourceCoordinator hält höchstens ein schweres TTS-Modell im VRAM
//!   und entlädt es vor einem Modellwechsel.
//! - Barge-in/Abbruch nutzt kooperative Cancellation-Tokens pro Turn.
//! - Provider-spezifische Aussprachebehandlung läuft über einen Adapter-Hook.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

// --------------------------------------------------------------------------- //
// Provider / Profile
// --------------------------------------------------------------------------- //

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    Local,
    Online,
}

/// Lizenzklasse eines Providers bezüglich kommerzieller Nutzung.
///
/// Trennt kommerziell nutzbare Provider von Modellen mit Non-Commercial-
/// Gewichten (z. B. k2-fsa/OmniVoice: CC-BY-NC). Ein `commercial_only`-Policy
/// oder Request lässt nur `CommercialAllowed` zu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LicenseClass {
    CommercialAllowed,
    NonCommercial,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gender {
    Male,
    Female,
    Neutral,
}

/// Datenschutzklassifikation eines Ausgabetextes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentPrivacy {
    Public,
    Internal,
    Confidential,
    LocalOnly,
}

impl ContentPrivacy {
    /// Nur ausdrücklich öffentliche Inhalte dürfen einen Online-Provider verlassen.
    pub fn allows_online(self) -> bool {
        matches!(self, Self::Public)
    }
}

/// Status der rechtlichen/commerziellen Nutzungsbedingungen eines Online-Dienstes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnlineTerms {
    Cleared,
    AccountRequired,
    TermsUnclear,
    NonCommercialOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceProfile {
    pub id: String,
    pub provider_id: String,
    pub display_name: String,
    pub gender: Gender,
    pub language: String,
    pub sample_rate: u32,
    pub streaming: bool,
    pub offline_capable: bool,
    pub speed_supported: bool,
    pub vram_mb: u32,
    /// Schlüssel für die provider-spezifische Aussprachebehandlung (z. B. `qwen_fast`, `voxcpm2`).
    pub pronunciation_engine: String,
    pub license: String,
    /// `true`, wenn die Stimme synthetisch erzeugt/designt ist und keine Referenzaufnahme nutzt.
    pub synthetic_voice: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCapabilities {
    pub streaming: bool,
    pub abort_supported: bool,
    pub chunk_ms: Option<u32>,
    pub requires_network: bool,
    pub requires_credentials: bool,
    pub supports_voice_design: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDescriptor {
    pub id: String,
    pub kind: ProviderKind,
    pub display_name: String,
    pub online_terms: Option<OnlineTerms>,
    pub license_class: LicenseClass,
    pub capabilities: ProviderCapabilities,
    pub profiles: Vec<VoiceProfile>,
}

// --------------------------------------------------------------------------- //
// Pronunciation hook
// --------------------------------------------------------------------------- //

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedText {
    pub engine: String,
    pub text: String,
}

/// Provider-spezifische Aussprachebehandlung. In V06B kann hier die bestehende
/// HF04-Pronunciation-Engine (`crate::pronunciation::plan`) je Engine-Key
/// angebunden werden; V06A liefert nur den Erweiterungspunkt.
pub trait PronunciationAdapter: Send + Sync {
    fn prepare(&self, engine: &str, text: &str) -> Result<PreparedText, String>;
}

#[derive(Debug, Default)]
pub struct PassthroughPronunciation;

impl PronunciationAdapter for PassthroughPronunciation {
    fn prepare(&self, engine: &str, text: &str) -> Result<PreparedText, String> {
        Ok(PreparedText {
            engine: engine.to_string(),
            text: text.trim().to_string(),
        })
    }
}

// --------------------------------------------------------------------------- //
// Request / Decision
// --------------------------------------------------------------------------- //

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingPolicy {
    pub allow_online: bool,
    pub offline_only: bool,
    /// Nur Provider mit `LicenseClass::CommercialAllowed` zulassen.
    pub commercial_only: bool,
}

impl Default for RoutingPolicy {
    fn default() -> Self {
        Self {
            allow_online: false,
            offline_only: true,
            commercial_only: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SynthesisRequest {
    pub text: String,
    pub privacy: ContentPrivacy,
    pub preferred_profile: Option<String>,
    pub allow_online: bool,
    pub offline_only: bool,
    pub commercial_only: bool,
    pub speed: Option<f32>,
}

impl SynthesisRequest {
    pub fn local(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            privacy: ContentPrivacy::Public,
            preferred_profile: None,
            allow_online: false,
            offline_only: true,
            commercial_only: false,
            speed: None,
        }
    }

    pub fn with_preferred(mut self, profile_id: &str) -> Self {
        self.preferred_profile = Some(profile_id.to_string());
        self
    }

    pub fn with_commercial_only(mut self, commercial_only: bool) -> Self {
        self.commercial_only = commercial_only;
        self
    }

    pub fn with_privacy(mut self, privacy: ContentPrivacy) -> Self {
        self.privacy = privacy;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivacyDecision {
    LocalOnly,
    OnlineAllowed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockReason {
    pub code: &'static str,
    pub detail: String,
}

impl BlockReason {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedRoute {
    pub provider_id: String,
    pub provider_kind: ProviderKind,
    pub profile: VoiceProfile,
    pub privacy_decision: PrivacyDecision,
    pub prepared: PreparedText,
    pub requires_network: bool,
    pub requires_credentials: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutePlan {
    pub primary: PlannedRoute,
    /// Nur vor dem ersten Audio-Chunk nutzbar (z. B. wenn lokaler Provider nicht lädt).
    pub fallbacks: Vec<PlannedRoute>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteError {
    UnknownProfile(String),
    PrivacyBlocked { profile_id: String },
    OfflineOnly { profile_id: String },
    NoRoute { blocked: Vec<BlockReason> },
    Pronunciation { engine: String, error: String },
}

// --------------------------------------------------------------------------- //
// Router
// --------------------------------------------------------------------------- //

pub struct VoiceRouter {
    providers: Vec<ProviderDescriptor>,
    /// Reihenfolge für Fallbacks; nur lokale Provider werden automatisch gewählt.
    fallback_providers: Vec<String>,
    policy: RoutingPolicy,
    pronunciation: Box<dyn PronunciationAdapter>,
}

impl Default for VoiceRouter {
    fn default() -> Self {
        Self::new(RoutingPolicy::default())
    }
}

impl VoiceRouter {
    pub fn new(policy: RoutingPolicy) -> Self {
        Self {
            providers: Vec::new(),
            fallback_providers: Vec::new(),
            policy,
            pronunciation: Box::new(PassthroughPronunciation),
        }
    }

    pub fn with_pronunciation(mut self, adapter: Box<dyn PronunciationAdapter>) -> Self {
        self.pronunciation = adapter;
        self
    }

    pub fn register_provider(&mut self, provider: ProviderDescriptor) {
        self.providers.push(provider);
    }

    pub fn set_fallback_providers(&mut self, provider_ids: Vec<String>) {
        self.fallback_providers = provider_ids;
    }

    pub fn set_policy(&mut self, policy: RoutingPolicy) {
        self.policy = policy;
    }

    pub fn profile(&self, profile_id: &str) -> Option<&VoiceProfile> {
        self.providers
            .iter()
            .flat_map(|p| p.profiles.iter())
            .find(|prof| prof.id == profile_id)
    }

    fn provider_for(&self, provider_id: &str) -> Option<&ProviderDescriptor> {
        self.providers.iter().find(|p| p.id == provider_id)
    }

    fn check_candidate(
        &self,
        provider: &ProviderDescriptor,
        profile: &VoiceProfile,
        req: &SynthesisRequest,
    ) -> Result<PrivacyDecision, BlockReason> {
        if (self.policy.commercial_only || req.commercial_only)
            && provider.license_class != LicenseClass::CommercialAllowed
        {
            return Err(BlockReason::new(
                "NON_COMMERCIAL_LICENSE",
                format!(
                    "Provider {} ist nicht für kommerzielle Nutzung freigegeben ({:?})",
                    provider.id, provider.license_class
                ),
            ));
        }
        if req.speed.is_some() && !profile.speed_supported {
            return Err(BlockReason::new(
                "SPEED_UNSUPPORTED",
                format!("Stimme {} unterstützt keinen Tempo-Parameter", profile.id),
            ));
        }
        match provider.kind {
            ProviderKind::Local => Ok(PrivacyDecision::LocalOnly),
            ProviderKind::Online => {
                if !req.privacy.allows_online() {
                    return Err(BlockReason::new(
                        "PRIVACY_LOCAL_ONLY",
                        format!(
                            "Inhalt {:?} darf nicht an Online-Provider {} gesendet werden",
                            req.privacy, provider.id
                        ),
                    ));
                }
                if self.policy.offline_only || req.offline_only {
                    return Err(BlockReason::new(
                        "OFFLINE_ONLY",
                        format!("Offline-Modus blockiert Online-Provider {}", provider.id),
                    ));
                }
                if !self.policy.allow_online || !req.allow_online {
                    return Err(BlockReason::new(
                        "ONLINE_NOT_PERMITTED",
                        format!("Keine Freigabe für Online-Provider {}", provider.id),
                    ));
                }
                match &provider.online_terms {
                    Some(OnlineTerms::Cleared) => Ok(PrivacyDecision::OnlineAllowed),
                    Some(OnlineTerms::AccountRequired) => Err(BlockReason::new(
                        "ACCOUNT_REQUIRED",
                        format!("Online-Provider {} erfordert Account/API-Key", provider.id),
                    )),
                    Some(OnlineTerms::TermsUnclear) => Err(BlockReason::new(
                        "TERMS_UNCLEAR",
                        format!("Nutzungsbedingungen von {} sind ungeklärt", provider.id),
                    )),
                    Some(OnlineTerms::NonCommercialOnly) => Err(BlockReason::new(
                        "NON_COMMERCIAL_ONLY",
                        format!("Online-Provider {} ist nur nicht-kommerziell nutzbar", provider.id),
                    )),
                    None => Err(BlockReason::new(
                        "TERMS_UNVERIFIED",
                        format!("Online-Provider {} hat keinen geprüften Lizenzstatus", provider.id),
                    )),
                }
            }
        }
    }

    fn make_route(
        &self,
        provider: &ProviderDescriptor,
        profile: &VoiceProfile,
        decision: PrivacyDecision,
        req: &SynthesisRequest,
    ) -> Result<PlannedRoute, RouteError> {
        let prepared = self
            .pronunciation
            .prepare(&profile.pronunciation_engine, &req.text)
            .map_err(|error| RouteError::Pronunciation {
                engine: profile.pronunciation_engine.clone(),
                error,
            })?;
        Ok(PlannedRoute {
            provider_id: provider.id.clone(),
            provider_kind: provider.kind,
            profile: profile.clone(),
            privacy_decision: decision,
            prepared,
            requires_network: provider.capabilities.requires_network,
            requires_credentials: provider.capabilities.requires_credentials,
        })
    }

    /// Löst eine Anfrage in eine erlaubte primäre Route plus Fallback-Kette auf.
    /// Die Entscheidung fällt vollständig vor dem ersten Audio-Chunk.
    pub fn resolve(&self, req: &SynthesisRequest) -> Result<RoutePlan, RouteError> {
        let mut candidates: Vec<(&ProviderDescriptor, &VoiceProfile)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        if let Some(preferred) = &req.preferred_profile {
            let (provider, profile) = self
                .providers
                .iter()
                .find_map(|p| {
                    p.profiles
                        .iter()
                        .find(|prof| prof.id == *preferred)
                        .map(|prof| (p, prof))
                })
                .ok_or_else(|| RouteError::UnknownProfile(preferred.clone()))?;
            seen.insert(profile.id.clone());
            candidates.push((provider, profile));
        }

        // 1) Lokale Fallback-Provider in konfigurierter Reihenfolge.
        // 2) Danach alle übrigen lokalen Provider in Registrierungsreihenfolge.
        // Online-Provider werden nie automatisch als Fallback gewählt.
        let mut ordered_provider_ids = self.fallback_providers.clone();
        for p in &self.providers {
            if p.kind == ProviderKind::Local && !ordered_provider_ids.contains(&p.id) {
                ordered_provider_ids.push(p.id.clone());
            }
        }
        for provider_id in ordered_provider_ids {
            let Some(provider) = self.provider_for(&provider_id) else {
                continue;
            };
            if provider.kind != ProviderKind::Local {
                continue;
            }
            for profile in &provider.profiles {
                if seen.insert(profile.id.clone()) {
                    candidates.push((provider, profile));
                }
            }
        }

        let preferred_id = req.preferred_profile.clone();
        let mut routes = Vec::new();
        let mut blocked = Vec::new();
        let mut preferred_block: Option<BlockReason> = None;

        for (provider, profile) in candidates {
            match self.check_candidate(provider, profile, req) {
                Ok(decision) => routes.push(self.make_route(provider, profile, decision, req)?),
                Err(reason) => {
                    if preferred_id.as_deref() == Some(profile.id.as_str()) {
                        preferred_block = Some(reason.clone());
                    }
                    blocked.push(reason);
                }
            }
        }

        if routes.is_empty() {
            if let Some(block) = preferred_block {
                if block.code == "PRIVACY_LOCAL_ONLY" {
                    return Err(RouteError::PrivacyBlocked {
                        profile_id: preferred_id.unwrap_or_default(),
                    });
                }
                if block.code == "OFFLINE_ONLY" {
                    return Err(RouteError::OfflineOnly {
                        profile_id: preferred_id.unwrap_or_default(),
                    });
                }
            }
            return Err(RouteError::NoRoute { blocked });
        }

        let mut iter = routes.into_iter();
        let primary = iter.next().expect("routes non-empty");
        Ok(RoutePlan {
            primary,
            fallbacks: iter.collect(),
        })
    }
}

// --------------------------------------------------------------------------- //
// Execution boundary (prototype)
// --------------------------------------------------------------------------- //

#[derive(Debug, Clone, PartialEq)]
pub struct AudioChunk {
    pub pcm: Vec<f32>,
    pub sample_rate: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    Cancelled,
    Offline,
    CredentialsMissing,
    NetworkUnavailable,
    Engine(String),
}

/// Ausführungs-Schnittstelle. Ein Provider darf nur über einen bereits durch
/// `VoiceRouter::resolve` freigegebenen `PlannedRoute` aufgerufen werden.
#[async_trait]
pub trait VoiceProvider: Send + Sync {
    fn descriptor(&self) -> &ProviderDescriptor;
    async fn synthesize(
        &self,
        profile: &VoiceProfile,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<Vec<AudioChunk>, ProviderError>;
}

/// Führt die Route aus und fällt nur dann auf den nächsten Kandidaten zurück,
/// wenn der primäre Provider **vor** dem ersten Audio-Chunk scheitert.
pub async fn execute_with_fallback(
    plan: &RoutePlan,
    providers: &[Arc<dyn VoiceProvider>],
    cancel: &TurnHandle,
) -> Result<(String, Vec<AudioChunk>), ProviderError> {
    let candidates = std::iter::once(&plan.primary).chain(plan.fallbacks.iter());
    let mut last_error = ProviderError::Engine("keine Route".to_string());
    for route in candidates {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        let Some(provider) = providers.iter().find(|p| p.descriptor().id == route.provider_id) else {
            last_error = ProviderError::Engine(format!("Provider {} nicht geladen", route.provider_id));
            continue;
        };
        if route.requires_network && cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        match provider
            .synthesize(&route.profile, &route.prepared.text, cancel.token())
            .await
        {
            Ok(audio) if !audio.is_empty() => return Ok((route.provider_id.clone(), audio)),
            Ok(_) => {
                last_error = ProviderError::Engine(format!("Provider {} lieferte kein Audio", route.provider_id));
            }
            Err(ProviderError::Cancelled) => return Err(ProviderError::Cancelled),
            Err(err) => last_error = err,
        }
    }
    Err(last_error)
}

/// Nach dem ersten Audio-Chunk ist ein Provider-Fallback nicht mehr erlaubt
/// (Barge-in beendet die Wiedergabe; der nächste Turn wird neu geroutet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackBoundary {
    BeforeFirstAudioChunk,
    AfterFirstAudioChunkBlocked,
}

pub fn fallback_allowed_after_audio_started() -> FallbackBoundary {
    FallbackBoundary::AfterFirstAudioChunkBlocked
}

// --------------------------------------------------------------------------- //
// Resource coordination
// --------------------------------------------------------------------------- //

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceBudget {
    pub max_vram_mb: u32,
    /// Reserviert für System/Desktop/Ollama; wird nie für ein TTS-Modell verplant.
    pub reserve_mb: u32,
}

impl ResourceBudget {
    pub fn usable_vram_mb(&self) -> u32 {
        self.max_vram_mb.saturating_sub(self.reserve_mb)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedModel {
    pub provider_id: String,
    pub vram_mb: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceEvent {
    Loaded { provider_id: String, vram_mb: u32 },
    Unloaded { provider_id: String, vram_mb: u32, reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceError {
    BudgetExceeded { requested_mb: u32, usable_mb: u32 },
}

/// Hält höchstens ein schweres TTS-Modell gleichzeitig geladen und entlädt es
/// vor einem Modellwechsel (VRAM-Freigabe). Leichtgewichtige Provider (z. B.
/// CPU-ONNX) können außerhalb dieses Budgets liegen.
pub struct ResourceCoordinator {
    budget: ResourceBudget,
    loaded: Option<LoadedModel>,
    events: Vec<ResourceEvent>,
}

impl ResourceCoordinator {
    pub fn new(budget: ResourceBudget) -> Self {
        Self {
            budget,
            loaded: None,
            events: Vec::new(),
        }
    }

    pub fn loaded(&self) -> Option<&LoadedModel> {
        self.loaded.as_ref()
    }

    pub fn usable_vram_mb(&self) -> u32 {
        self.budget.usable_vram_mb()
    }

    pub fn events(&self) -> &[ResourceEvent] {
        &self.events
    }

    /// Lädt ein Modell; ein zuvor geladenes Modell wird vorher entladen.
    /// Ist das neue Modell zu groß, bleibt der vorherige Zustand erhalten.
    pub fn acquire(&mut self, provider_id: &str, vram_mb: u32) -> Result<Vec<ResourceEvent>, ResourceError> {
        let usable = self.budget.usable_vram_mb();
        if vram_mb > usable {
            return Err(ResourceError::BudgetExceeded {
                requested_mb: vram_mb,
                usable_mb: usable,
            });
        }
        let mut emitted = Vec::new();
        if let Some(prev) = self.loaded.take() {
            if prev.provider_id != provider_id {
                let ev = ResourceEvent::Unloaded {
                    provider_id: prev.provider_id,
                    vram_mb: prev.vram_mb,
                    reason: format!("Modellwechsel zu {}", provider_id),
                };
                self.events.push(ev.clone());
                emitted.push(ev);
            } else if prev.vram_mb >= vram_mb {
                // Already loaded with enough memory; keep it resident.
                let kept = LoadedModel {
                    provider_id: provider_id.to_string(),
                    vram_mb: prev.vram_mb,
                };
                self.loaded = Some(kept);
                return Ok(emitted);
            }
        }
        let ev = ResourceEvent::Loaded {
            provider_id: provider_id.to_string(),
            vram_mb,
        };
        self.events.push(ev.clone());
        emitted.push(ev);
        self.loaded = Some(LoadedModel {
            provider_id: provider_id.to_string(),
            vram_mb,
        });
        Ok(emitted)
    }

    /// Entlädt das aktuell geladene Modell (z. B. am Sitzungsende).
    pub fn release(&mut self, reason: &str) -> Option<ResourceEvent> {
        let prev = self.loaded.take()?;
        let ev = ResourceEvent::Unloaded {
            provider_id: prev.provider_id,
            vram_mb: prev.vram_mb,
            reason: reason.to_string(),
        };
        self.events.push(ev.clone());
        Some(ev)
    }

    pub fn used_vram_mb(&self) -> u32 {
        self.loaded.as_ref().map(|m| m.vram_mb).unwrap_or(0)
    }
}

// --------------------------------------------------------------------------- //
// Barge-in / cancellation
// --------------------------------------------------------------------------- //

#[derive(Debug, Clone)]
pub struct TurnHandle {
    generation: u64,
    token: CancellationToken,
}

impl TurnHandle {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    pub fn cancel(&self) {
        self.token.cancel();
    }
}

struct TurnInner {
    generation: AtomicU64,
    current: Mutex<CancellationToken>,
}

/// Pro Turn ein Cancellation-Token. Barge-in bricht den laufenden Turn ab und
/// ein neuer Turn erhält ein frisches, nicht abgebrochenes Token.
#[derive(Clone)]
pub struct TurnController {
    inner: Arc<TurnInner>,
}

impl Default for TurnController {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnController {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(TurnInner {
                generation: AtomicU64::new(0),
                current: Mutex::new(CancellationToken::new()),
            }),
        }
    }

    pub fn begin_turn(&self) -> TurnHandle {
        let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let token = CancellationToken::new();
        *self.inner.current.lock().expect("turn lock poisoned") = token.clone();
        TurnHandle { generation, token }
    }

    /// Barge-in: laufenden Turn sofort kooperativ abbrechen.
    pub fn barge_in(&self) -> u64 {
        let generation = self.inner.generation.load(Ordering::SeqCst);
        if let Ok(current) = self.inner.current.lock() {
            current.cancel();
        }
        generation
    }

    pub fn current_generation(&self) -> u64 {
        self.inner.generation.load(Ordering::SeqCst)
    }
}

// --------------------------------------------------------------------------- //
// Built-in V06A provider descriptors (documentation / reference, no cloud calls)
// --------------------------------------------------------------------------- //

fn local_profile(
    id: &str,
    provider_id: &str,
    display_name: &str,
    gender: Gender,
    sample_rate: u32,
    vram_mb: u32,
    pronunciation_engine: &str,
    license: &str,
) -> VoiceProfile {
    VoiceProfile {
        id: id.to_string(),
        provider_id: provider_id.to_string(),
        display_name: display_name.to_string(),
        gender,
        language: "de".to_string(),
        sample_rate,
        streaming: true,
        offline_capable: true,
        speed_supported: false,
        vram_mb,
        pronunciation_engine: pronunciation_engine.to_string(),
        license: license.to_string(),
        synthetic_voice: true,
    }
}

/// Liefert die V06A-Providerbeschreibungen für Routing-Tests und die
/// Architektur-Dokumentation. Online-Einträge sind absichtlich nicht `Cleared`
/// und werden daher niemals automatisch gewählt.
pub fn v06a_reference_providers() -> Vec<ProviderDescriptor> {
    vec![
        ProviderDescriptor {
            id: "qwen17_local".to_string(),
            kind: ProviderKind::Local,
            display_name: "Qwen3-TTS 1.7B (lokal, faster-qwen3-tts)".to_string(),
            online_terms: None,
            license_class: LicenseClass::CommercialAllowed,
            capabilities: ProviderCapabilities {
                streaming: true,
                abort_supported: true,
                chunk_ms: Some(640),
                requires_network: false,
                requires_credentials: false,
                supports_voice_design: false,
            },
            profiles: vec![
                local_profile(
                    "qwen17_aiden",
                    "qwen17_local",
                    "Aiden",
                    Gender::Male,
                    24_000,
                    4_500,
                    "qwen_fast",
                    "Apache-2.0 (Modell), MIT (faster-qwen3-tts), synthetische Preset-Stimme",
                ),
                local_profile(
                    "qwen17_serena",
                    "qwen17_local",
                    "Serena",
                    Gender::Female,
                    24_000,
                    4_500,
                    "qwen_fast",
                    "Apache-2.0 (Modell), MIT (faster-qwen3-tts), synthetische Preset-Stimme",
                ),
            ],
        },
        ProviderDescriptor {
            id: "voxcpm2_local".to_string(),
            kind: ProviderKind::Local,
            display_name: "VoxCPM2 (lokal, Voice Design)".to_string(),
            online_terms: None,
            license_class: LicenseClass::CommercialAllowed,
            capabilities: ProviderCapabilities {
                streaming: true,
                abort_supported: true,
                chunk_ms: Some(160),
                requires_network: false,
                requires_credentials: false,
                supports_voice_design: true,
            },
            profiles: vec![
                local_profile(
                    "voxcpm2_male",
                    "voxcpm2_local",
                    "VoxCPM2 Mann",
                    Gender::Male,
                    48_000,
                    5_700,
                    "voxcpm2",
                    "Apache-2.0; synthetische Voice-Design-Stimme ohne Referenzaufnahme",
                ),
                local_profile(
                    "voxcpm2_female",
                    "voxcpm2_local",
                    "VoxCPM2 Frau",
                    Gender::Female,
                    48_000,
                    5_700,
                    "voxcpm2",
                    "Apache-2.0; synthetische Voice-Design-Stimme ohne Referenzaufnahme",
                ),
            ],
        },
        ProviderDescriptor {
            id: "cartesia_sonic".to_string(),
            kind: ProviderKind::Online,
            display_name: "Cartesia Sonic 3.6 (Online-Referenz)".to_string(),
            online_terms: Some(OnlineTerms::AccountRequired),
            license_class: LicenseClass::Unknown,
            capabilities: ProviderCapabilities {
                streaming: true,
                abort_supported: true,
                chunk_ms: None,
                requires_network: true,
                requires_credentials: true,
                supports_voice_design: false,
            },
            profiles: vec![VoiceProfile {
                id: "online_cartesia_sonic36".to_string(),
                provider_id: "cartesia_sonic".to_string(),
                display_name: "Cartesia Sonic 3.6".to_string(),
                gender: Gender::Neutral,
                language: "de".to_string(),
                sample_rate: 44_100,
                streaming: true,
                offline_capable: false,
                speed_supported: false,
                vram_mb: 0,
                pronunciation_engine: "cartesia".to_string(),
                license: "proprietär; Account/API-Key, Kommerzialisierung erst Pro-Plan".to_string(),
                synthetic_voice: true,
            }],
        },
        ProviderDescriptor {
            id: "elevenlabs".to_string(),
            kind: ProviderKind::Online,
            display_name: "ElevenLabs (Online-Qualitätsreferenz)".to_string(),
            online_terms: Some(OnlineTerms::AccountRequired),
            license_class: LicenseClass::Unknown,
            capabilities: ProviderCapabilities {
                streaming: true,
                abort_supported: true,
                chunk_ms: None,
                requires_network: true,
                requires_credentials: true,
                supports_voice_design: true,
            },
            profiles: vec![VoiceProfile {
                id: "online_elevenlabs_v4".to_string(),
                provider_id: "elevenlabs".to_string(),
                display_name: "ElevenLabs v4".to_string(),
                gender: Gender::Neutral,
                language: "de".to_string(),
                sample_rate: 44_100,
                streaming: true,
                offline_capable: false,
                speed_supported: false,
                vram_mb: 0,
                pronunciation_engine: "elevenlabs".to_string(),
                license: "proprietär; kommerzielle Rechte nur in bezahlten Plänen".to_string(),
                synthetic_voice: true,
            }],
        },
        ProviderDescriptor {
            id: "edge_neural".to_string(),
            kind: ProviderKind::Online,
            display_name: "Microsoft Edge Neural TTS (Vergleichsreferenz)".to_string(),
            online_terms: Some(OnlineTerms::TermsUnclear),
            license_class: LicenseClass::Unknown,
            capabilities: ProviderCapabilities {
                streaming: true,
                abort_supported: true,
                chunk_ms: None,
                requires_network: true,
                requires_credentials: false,
                supports_voice_design: false,
            },
            profiles: vec![VoiceProfile {
                id: "online_edge_neural".to_string(),
                provider_id: "edge_neural".to_string(),
                display_name: "Edge Neural".to_string(),
                gender: Gender::Neutral,
                language: "de".to_string(),
                sample_rate: 24_000,
                streaming: true,
                offline_capable: false,
                speed_supported: false,
                vram_mb: 0,
                pronunciation_engine: "edge".to_string(),
                license: "Nutzungsbedingungen ungeklärt; nicht als produktiver Kern".to_string(),
                synthetic_voice: true,
            }],
        },
    ]
}
