//! V06A-HF01 – isolierter OmniVoice-Prototyp (Architektur, keine produktive Integration).
//!
//! Der Prototyp ergänzt die V06A-Provider-Architektur um:
//! - OmniVoice-Deskriptoren (PyTorch CUDA/CPU und omnivoice.cpp GGUF) mit
//!   getrennter Lizenzklasse `LicenseClass::NonCommercial` (Gewichte CC-BY-NC,
//!   Audio-Tokenizer Boson Higgs Audio 2 Community License + Meta Llama 3).
//! - Isolierte lokale Prozess-/IPC-Grenze: Named Pipe (`\\.\pipe\...`) mit
//!   Längenpräfix-Framing, Token-Authentifizierung und Eingabevalidierung;
//!   Texte werden nie über Kommandozeilenargumente übergeben.
//! - Ehrliche Streaming-/Abbruch-Klassifikation: OmniVoice liefert in den
//!   vermessenen Varianten kein echtes inkrementelles Audio (PyTorch Vollaudio,
//!   tts-server HTTP-Chunks erst nach Abschluss, CLI satzweise).
//! - Barge-in-/AEC-Kompatibilität über CancellationToken + harten Worker-Stopp.
//! - Austauschbare Stimmprofile (eigener Clone, synthetisches Voice Design).
//! - Bewertung der Upstream-HTTP-Sicherheit (Wildcard-CORS, keine Auth).

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::nextgen_voice::{
    Gender, LicenseClass, ProviderCapabilities, ProviderDescriptor, ProviderKind, ResourceBudget,
    ResourceCoordinator, ResourceError, ResourceEvent, VoiceProfile,
};

pub const OMNIVOICE_PYTORCH_PROVIDER_ID: &str = "omnivoice_pytorch_local";
pub const OMNIVOICE_GGUF_PROVIDER_ID: &str = "omnivoice_gguf_local";
pub const OMNIVOICE_GGUF_Q4_PROVIDER_ID: &str = "omnivoice_gguf_q4_local";
pub const OMNIVOICE_GGUF_Q8_PROVIDER_ID: &str = "omnivoice_gguf_q8_local";
pub const OMNIVOICE_GGUF_BF16_PROVIDER_ID: &str = "omnivoice_gguf_bf16_local";

pub const OMNIVOICE_CLONE_PROFILE_ID: &str = "omnivoice_gguf_clone_own_voice";
pub const OMNIVOICE_PYTORCH_CLONE_PROFILE_ID: &str = "omnivoice_pytorch_clone_own_voice";
pub const OMNIVOICE_DESIGN_PROFILE_ID: &str = "omnivoice_gguf_design_low_male";
pub const OMNIVOICE_PYTORCH_DESIGN_PROFILE_ID: &str = "omnivoice_pytorch_design_low_male";

pub const LICENSES_OMNIVOICE: &str = "Gewichte: CC-BY-NC (k2-fsa/OmniVoice); Audio-Tokenizer: Boson Higgs Audio 2 Community License + Meta Llama 3 Terms; Code: Apache-2.0 (OmniVoice), MIT (omnivoice.cpp)";
pub const DESIGN_INSTRUCT: &str = "middle-aged, low pitch";

// --------------------------------------------------------------------------- //
// Runtime / Streaming / Abort
// --------------------------------------------------------------------------- //

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmniVoiceQuant {
    Q4Km,
    Q8Zero,
    Bf16,
}

impl OmniVoiceQuant {
    pub fn label(self) -> &'static str {
        match self {
            Self::Q4Km => "Q4_K_M",
            Self::Q8Zero => "Q8_0",
            Self::Bf16 => "BF16",
        }
    }

    fn base_gguf(self) -> &'static str {
        match self {
            Self::Q4Km => "omnivoice-base-Q4_K_M.gguf",
            Self::Q8Zero => "omnivoice-base-Q8_0.gguf",
            Self::Bf16 => "omnivoice-base-BF16.gguf",
        }
    }

    fn tokenizer_gguf(self) -> &'static str {
        match self {
            Self::Q4Km => "omnivoice-tokenizer-Q4_K_M.gguf",
            Self::Q8Zero => "omnivoice-tokenizer-Q8_0.gguf",
            Self::Bf16 => "omnivoice-tokenizer-BF16.gguf",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmniVoiceRuntime {
    PytorchCudaFp16,
    PytorchCpu,
    GgufVulkan(OmniVoiceQuant),
    GgufCpu(OmniVoiceQuant),
}

/// Ehrliche Einordnung der Audioausgabe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamingMode {
    /// Komplette Datei nach Ende der Generierung (PyTorch `model.generate`).
    FullUtterance,
    /// HTTP-chunked PCM, aber alle Chunks entstehen erst nach MaskGIT + CodecDecode.
    HttpChunkedTailOnly,
    /// CLI `--stream-by-line`: eine WAV-Datei je Satz/Zeile, kein Frame-Streaming.
    SentenceWavStdout,
}

impl StreamingMode {
    /// Keine dieser Varianten liefert echtes inkrementelles Audio während der Generierung.
    pub fn is_incremental(self) -> bool {
        false
    }

    /// Erster Ton erscheint erst nach Abschluss der Generierung (bei Satz-Streaming nach dem ersten Satz).
    pub fn first_audio_equals_full_generation(self) -> bool {
        !matches!(self, Self::SentenceWavStdout)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortMode {
    /// Worker-Prozess beenden (PyTorch Sidecar); gemessene Abbruchlatenz ~116 ms.
    ProcessKill,
    /// Stream trennen; tts-server bemerkt Trennung erst spät und arbeitet weiter (gemessen ~9-10 s).
    DisconnectThenWait,
}

impl OmniVoiceRuntime {
    pub fn provider_id(self) -> &'static str {
        match self {
            Self::PytorchCudaFp16 | Self::PytorchCpu => OMNIVOICE_PYTORCH_PROVIDER_ID,
            Self::GgufVulkan(OmniVoiceQuant::Q4Km) | Self::GgufCpu(OmniVoiceQuant::Q4Km) => {
                OMNIVOICE_GGUF_Q4_PROVIDER_ID
            }
            Self::GgufVulkan(OmniVoiceQuant::Q8Zero) | Self::GgufCpu(OmniVoiceQuant::Q8Zero) => {
                OMNIVOICE_GGUF_Q8_PROVIDER_ID
            }
            Self::GgufVulkan(OmniVoiceQuant::Bf16) | Self::GgufCpu(OmniVoiceQuant::Bf16) => {
                OMNIVOICE_GGUF_BF16_PROVIDER_ID
            }
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::PytorchCudaFp16 => "OmniVoice PyTorch CUDA fp16",
            Self::PytorchCpu => "OmniVoice PyTorch CPU fp32",
            Self::GgufVulkan(OmniVoiceQuant::Q4Km) => "OmniVoice GGUF Q4_K_M (Vulkan0)",
            Self::GgufVulkan(OmniVoiceQuant::Q8Zero) => "OmniVoice GGUF Q8_0 (Vulkan0)",
            Self::GgufVulkan(OmniVoiceQuant::Bf16) => "OmniVoice GGUF BF16 (Vulkan0)",
            Self::GgufCpu(OmniVoiceQuant::Q4Km) => "OmniVoice GGUF Q4_K_M (CPU)",
            Self::GgufCpu(OmniVoiceQuant::Q8Zero) => "OmniVoice GGUF Q8_0 (CPU)",
            Self::GgufCpu(OmniVoiceQuant::Bf16) => "OmniVoice GGUF BF16 (CPU)",
        }
    }

    pub fn streaming_mode(self) -> StreamingMode {
        match self {
            Self::PytorchCudaFp16 | Self::PytorchCpu => StreamingMode::FullUtterance,
            Self::GgufVulkan(_) | Self::GgufCpu(_) => StreamingMode::HttpChunkedTailOnly,
        }
    }

    pub fn abort_mode(self) -> AbortMode {
        match self {
            Self::PytorchCudaFp16 | Self::PytorchCpu => AbortMode::ProcessKill,
            Self::GgufVulkan(_) | Self::GgufCpu(_) => AbortMode::DisconnectThenWait,
        }
    }

    /// Konservative VRAM-Budgetschätzung in MB (Messwerte siehe Bericht:
    /// nvidia-smi-Gerätedelta PyTorch ~2,1 GB, Q4 ~0,61 GB, Q8 ~0,93 GB, BF16 ~1,53 GB).
    pub fn vram_budget_mb(self) -> u32 {
        match self {
            Self::PytorchCudaFp16 => 2_600,
            Self::PytorchCpu => 0,
            Self::GgufVulkan(OmniVoiceQuant::Q4Km) => 700,
            Self::GgufVulkan(OmniVoiceQuant::Q8Zero) => 1_000,
            Self::GgufVulkan(OmniVoiceQuant::Bf16) => 1_600,
            Self::GgufCpu(_) => 0,
        }
    }

    /// Konservative RAM-Budgetschätzung in MB (gemessene Peak-Werte: PyTorch ~2,1 GB,
    /// Q4 ~0,37 GB, Q8 Start/Registrierung ~1,23 GB, BF16 Start/Registrierung ~1,38 GB).
    pub fn ram_budget_mb(self) -> u32 {
        match self {
            Self::PytorchCudaFp16 => 2_400,
            Self::PytorchCpu => 3_200,
            Self::GgufVulkan(OmniVoiceQuant::Q4Km) | Self::GgufCpu(OmniVoiceQuant::Q4Km) => 512,
            Self::GgufVulkan(OmniVoiceQuant::Q8Zero) | Self::GgufCpu(OmniVoiceQuant::Q8Zero) => 1_280,
            Self::GgufVulkan(OmniVoiceQuant::Bf16) | Self::GgufCpu(OmniVoiceQuant::Bf16) => 1_536,
        }
    }
}

/// Satzweise CLI-Ausgabe (`omnivoice-tts --stream-by-line -o -`) ist kein inkrementelles Frame-Streaming.
pub fn cli_streaming_mode() -> StreamingMode {
    StreamingMode::SentenceWavStdout
}

// --------------------------------------------------------------------------- //
// Provider descriptors / profiles
// --------------------------------------------------------------------------- //

fn omnivoice_profile(
    id: &str,
    provider_id: &str,
    display_name: &str,
    gender: Gender,
    streaming: bool,
    vram_mb: u32,
    synthetic_voice: bool,
) -> VoiceProfile {
    VoiceProfile {
        id: id.to_string(),
        provider_id: provider_id.to_string(),
        display_name: display_name.to_string(),
        gender,
        language: "de".to_string(),
        sample_rate: 24_000,
        streaming,
        offline_capable: true,
        speed_supported: false,
        vram_mb,
        pronunciation_engine: "omnivoice".to_string(),
        license: LICENSES_OMNIVOICE.to_string(),
        synthetic_voice,
    }
}

fn omnivoice_descriptor(
    id: &str,
    display_name: &str,
    vram_mb: u32,
    profile_id: &str,
    profile_name: &str,
    gender: Gender,
    synthetic_voice: bool,
) -> ProviderDescriptor {
    ProviderDescriptor {
        id: id.to_string(),
        kind: ProviderKind::Local,
        display_name: display_name.to_string(),
        online_terms: None,
        // Gewichte CC-BY-NC -> nicht kommerziell; unabhaengig von Code-Lizenz (MIT/Apache-2.0).
        license_class: LicenseClass::NonCommercial,
        capabilities: ProviderCapabilities {
            // Kein echtes inkrementelles Streaming und kein fester Chunk-Rhythmus.
            streaming: false,
            abort_supported: true,
            chunk_ms: None,
            requires_network: false,
            requires_credentials: false,
            supports_voice_design: true,
        },
        profiles: vec![omnivoice_profile(
            profile_id,
            id,
            profile_name,
            gender,
            false,
            vram_mb,
            synthetic_voice,
        )],
    }
}

/// Liefert austauschbare OmniVoice-Deskriptoren (PyTorch, GGUF Q4/Q8/BF16) für
/// Routing- und Architekturtests. Alle sind `LicenseClass::NonCommercial`.
pub fn v06a_hf01_omnivoice_providers() -> Vec<ProviderDescriptor> {
    vec![
        omnivoice_descriptor(
            OMNIVOICE_PYTORCH_PROVIDER_ID,
            "OmniVoice PyTorch (isoliert, CUDA fp16)",
            OmniVoiceRuntime::PytorchCudaFp16.vram_budget_mb(),
            OMNIVOICE_PYTORCH_CLONE_PROFILE_ID,
            "Eigene Stimme – PyTorch Clone (Referenz 15,4 s)",
            Gender::Neutral,
            false,
        ),
        omnivoice_descriptor(
            OMNIVOICE_GGUF_PROVIDER_ID,
            "OmniVoice GGUF (isoliert, omnivoice.cpp Vulkan/CPU)",
            0,
            OMNIVOICE_CLONE_PROFILE_ID,
            "Eigene Stimme – GGUF Clone (Referenz 15,4 s)",
            Gender::Neutral,
            false,
        ),
        omnivoice_descriptor(
            OMNIVOICE_GGUF_Q4_PROVIDER_ID,
            "OmniVoice GGUF Q4_K_M (isoliert, Vulkan0)",
            OmniVoiceRuntime::GgufVulkan(OmniVoiceQuant::Q4Km).vram_budget_mb(),
            "omnivoice_gguf_q4_clone_own_voice",
            "Eigene Stimme – GGUF Q4_K_M Clone",
            Gender::Neutral,
            false,
        ),
        omnivoice_descriptor(
            OMNIVOICE_GGUF_Q8_PROVIDER_ID,
            "OmniVoice GGUF Q8_0 (isoliert, Vulkan0)",
            OmniVoiceRuntime::GgufVulkan(OmniVoiceQuant::Q8Zero).vram_budget_mb(),
            "omnivoice_gguf_q8_clone_own_voice",
            "Eigene Stimme – GGUF Q8_0 Clone",
            Gender::Neutral,
            false,
        ),
        omnivoice_descriptor(
            OMNIVOICE_GGUF_BF16_PROVIDER_ID,
            "OmniVoice GGUF BF16 (isoliert, Vulkan0)",
            OmniVoiceRuntime::GgufVulkan(OmniVoiceQuant::Bf16).vram_budget_mb(),
            "omnivoice_gguf_bf16_clone_own_voice",
            "Eigene Stimme – GGUF BF16 Clone",
            Gender::Neutral,
            false,
        ),
        omnivoice_descriptor(
            OMNIVOICE_GGUF_PROVIDER_ID,
            "Voice Design – GGUF (low male)",
            0,
            OMNIVOICE_DESIGN_PROFILE_ID,
            "Voice Design – mittelalter Mann, tiefe Stimme",
            Gender::Male,
            true,
        ),
    ]
}

/// Fügt Desig­nprofile den bestehenden Provider-Deskriptoren hinzu (austauschbare Profile).
pub fn with_omnivoice_design_profiles(mut providers: Vec<ProviderDescriptor>) -> Vec<ProviderDescriptor> {
    for provider in &mut providers {
        let design_profile = match provider.id.as_str() {
            OMNIVOICE_GGUF_PROVIDER_ID => Some((
                OMNIVOICE_DESIGN_PROFILE_ID,
                "Voice Design – mittelalter Mann, tiefe Stimme",
                "omnivoice_gguf_design_low_male",
            )),
            OMNIVOICE_PYTORCH_PROVIDER_ID => Some((
                OMNIVOICE_PYTORCH_DESIGN_PROFILE_ID,
                "Voice Design – mittelalter Mann, tiefe Stimme (PyTorch)",
                "omnivoice_pytorch_design_low_male",
            )),
            _ => None,
        };
        if let Some((id, name, _)) = design_profile {
            if !provider.profiles.iter().any(|p| p.id == id) {
                provider.profiles.push(omnivoice_profile(
                    id,
                    &provider.id,
                    name,
                    Gender::Male,
                    false,
                    OmniVoiceRuntime::PytorchCudaFp16
                        .vram_budget_mb()
                        .min(2_600),
                    true,
                ));
            }
        }
    }
    providers
}

// --------------------------------------------------------------------------- //
// Clone authorization / profile validation
// --------------------------------------------------------------------------- //

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneAuthorization {
    pub profile_id: String,
    pub reference_wav: PathBuf,
    pub reference_text: String,
    pub reference_duration_ms: u32,
    /// Dokumentierte Einwilligungsgrundlage, z. B. "eigene Aufnahme, VoiceStudio-Profil profile01".
    pub consent_basis: String,
}

/// Prüft die Grenzen der Referenzaufnahme (PyTorch `ref_text`: maximal 20 s;
/// 15,4-s-Ausschnitt der eigenen 25,98-s-Aufnahme wurde verwendet).
pub fn validate_clone_authorization(auth: &CloneAuthorization) -> Result<(), String> {
    if auth.profile_id.trim().is_empty() {
        return Err("Stimmprofil-ID fehlt".to_string());
    }
    if !auth.reference_wav.is_absolute() {
        return Err("Referenz-WAV muss ein absoluter Pfad sein".to_string());
    }
    if !auth
        .reference_wav
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("wav"))
        .unwrap_or(false)
    {
        return Err("Referenz muss eine WAV-Datei sein (kein WebM/Container-Umweg)".to_string());
    }
    if auth.reference_text.trim().is_empty() {
        return Err("Referenztranskript fehlt (ref_text erforderlich)".to_string());
    }
    if auth.consent_basis.trim().is_empty() {
        return Err("Einwilligungsgrundlage (consent_basis) fehlt".to_string());
    }
    let basis = auth.consent_basis.to_lowercase();
    if basis.contains("fremd") || basis.contains("dritte") || basis.contains("third party") {
        return Err("Referenz einer dritten Person ist ohne gesonderte Zustimmung nicht zulässig".to_string());
    }
    if auth.reference_duration_ms < 3_000 {
        return Err("Referenz kürzer als 3 s (Cloning unzuverlässig)".to_string());
    }
    if auth.reference_duration_ms > 20_000 {
        return Err("Referenz länger als 20 s (PyTorch ref_text-Limit CLONE_REF_TEXT_MAX_SECONDS=20)".to_string());
    }
    Ok(())
}

// --------------------------------------------------------------------------- //
// Isolated process plan (no shell, no text on argv)
// --------------------------------------------------------------------------- //

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub working_dir: PathBuf,
    pub uses_shell: bool,
    /// Texte werden ausschließlich über die lokale IPC-Strecke übertragen.
    pub text_on_command_line: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    EmptyPath(&'static str),
    InvalidPort(u16),
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPath(what) => write!(f, "Pfad fehlt: {what}"),
            Self::InvalidPort(p) => write!(f, "ungültiger lokaler Port: {p} (erlaubt 1024-65535)"),
        }
    }
}

impl std::error::Error for PlanError {}

impl OmniVoiceRuntime {
    /// Erzeugt einen expliziten Prozessplan (kein Shell-Aufruf, Loopback-only beim HTTP-Server).
    /// `python_exe`, `binary_dir`, `models_dir` müssen absolut sein.
    pub fn process_plan(
        self,
        python_exe: &Path,
        binary_dir: &Path,
        models_dir: &Path,
        port: u16,
    ) -> Result<ProcessPlan, PlanError> {
        if python_exe.as_os_str().is_empty() {
            return Err(PlanError::EmptyPath("python_exe"));
        }
        if binary_dir.as_os_str().is_empty() {
            return Err(PlanError::EmptyPath("binary_dir"));
        }
        if models_dir.as_os_str().is_empty() {
            return Err(PlanError::EmptyPath("models_dir"));
        }
        match self {
            Self::PytorchCudaFp16 | Self::PytorchCpu => {
                let cuda = matches!(self, Self::PytorchCudaFp16);
                Ok(ProcessPlan {
                    program: python_exe.to_path_buf(),
                    args: vec![
                        "-I".to_string(),
                        "-u".to_string(),
                        binary_dir.join("torch_worker.py").to_string_lossy().to_string(),
                        "--model-dir".to_string(),
                        models_dir.to_string_lossy().to_string(),
                        "--device".to_string(),
                        if cuda { "cuda" } else { "cpu" }.to_string(),
                        "--dtype".to_string(),
                        if cuda { "float16" } else { "float32" }.to_string(),
                    ],
                    env: vec![
                        ("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string()),
                        ("HF_HUB_OFFLINE".to_string(), "1".to_string()),
                        ("TRANSFORMERS_OFFLINE".to_string(), "1".to_string()),
                        ("TORCH_COMPILE_DISABLE".to_string(), "1".to_string()),
                    ],
                    working_dir: binary_dir.to_path_buf(),
                    uses_shell: false,
                    text_on_command_line: false,
                })
            }
            Self::GgufVulkan(quant) | Self::GgufCpu(quant) => {
                if port < 1024 {
                    return Err(PlanError::InvalidPort(port));
                }
                let vulkan = matches!(self, Self::GgufVulkan(_));
                let mut args = vec![
                    "--model".to_string(),
                    models_dir.join(quant.base_gguf()).to_string_lossy().to_string(),
                    "--codec".to_string(),
                    models_dir.join(quant.tokenizer_gguf()).to_string_lossy().to_string(),
                    "--host".to_string(),
                    "127.0.0.1".to_string(),
                    "--port".to_string(),
                    port.to_string(),
                ];
                if !vulkan {
                    args.push("--threads".to_string());
                    args.push("4".to_string());
                }
                Ok(ProcessPlan {
                    program: binary_dir.join("tts-server-windows-x86_64.exe"),
                    args,
                    env: vec![
                        (
                            "GGML_BACKEND".to_string(),
                            if vulkan { "Vulkan0" } else { "CPU" }.to_string(),
                        ),
                        ("GGML_BACKEND_DL".to_string(), "1".to_string()),
                    ],
                    working_dir: binary_dir.to_path_buf(),
                    uses_shell: false,
                    text_on_command_line: false,
                })
            }
        }
    }
}

// --------------------------------------------------------------------------- //
// IPC framing + authentication (Named Pipe / length-prefixed)
// --------------------------------------------------------------------------- //

pub const IPC_MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const IPC_MAX_TEXT_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcError {
    FrameTooLarge(usize),
    EmptyFrame,
    TruncatedFrame,
    MalformedJson(String),
    Unauthorized,
    InvalidRequest(String),
    InvalidPolicy(String),
    Io(String),
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooLarge(n) => write!(f, "IPC-Frame zu groß: {n} Bytes"),
            Self::EmptyFrame => write!(f, "leerer IPC-Frame"),
            Self::TruncatedFrame => write!(f, "unvollständiger IPC-Frame"),
            Self::MalformedJson(e) => write!(f, "ungültiges IPC-JSON: {e}"),
            Self::Unauthorized => write!(f, "IPC-Authentifizierung fehlgeschlagen"),
            Self::InvalidRequest(e) => write!(f, "ungültige IPC-Anfrage: {e}"),
            Self::InvalidPolicy(e) => write!(f, "ungültige IPC-Sicherheitsrichtlinie: {e}"),
            Self::Io(e) => write!(f, "IPC-I/O-Fehler: {e}"),
        }
    }
}

impl std::error::Error for IpcError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OmniVoiceIpcRequest {
    pub auth_token: String,
    pub profile_id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmniVoiceIpcResponse {
    pub ok: bool,
    pub error: Option<String>,
    pub payload: Option<String>,
}

/// Sicherheitsrichtlinie für die lokale Strecke. Der Upstream-HTTP-Server mit
/// Wildcard-CORS und ohne Auth darf nie direkt aus der UI angesprochen werden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcSecurityPolicy {
    pub pipe_name: String,
    pub require_auth_token: bool,
    pub allow_wildcard_cors: bool,
    pub expose_http_to_ui: bool,
}

impl IpcSecurityPolicy {
    pub fn named_pipe(pipe_name: impl Into<String>) -> Self {
        Self {
            pipe_name: pipe_name.into(),
            require_auth_token: true,
            allow_wildcard_cors: false,
            expose_http_to_ui: false,
        }
    }

    pub fn validate(&self) -> Result<(), IpcError> {
        if !self.pipe_name.starts_with(r"\\.\pipe\") || self.pipe_name.len() > 200 {
            return Err(IpcError::InvalidPolicy(
                "Named-Pipe-Name muss mit \\\\.\\pipe\\ beginnen und kurz sein".to_string(),
            ));
        }
        if !self.require_auth_token {
            return Err(IpcError::InvalidPolicy(
                "Token-Authentifizierung darf nicht deaktiviert werden".to_string(),
            ));
        }
        if self.allow_wildcard_cors || self.expose_http_to_ui {
            return Err(IpcError::InvalidPolicy(
                "Upstream-HTTP mit Wildcard-CORS/ohne Auth darf nicht an die UI exponiert werden"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn authorize_ipc_request(
    req: &OmniVoiceIpcRequest,
    expected_token: &str,
    policy: &IpcSecurityPolicy,
) -> Result<(), IpcError> {
    policy.validate()?;
    if expected_token.len() < 16 {
        return Err(IpcError::InvalidPolicy(
            "Auth-Token muss mindestens 16 Zeichen lang sein".to_string(),
        ));
    }
    if req.auth_token.is_empty()
        || !constant_time_eq(req.auth_token.as_bytes(), expected_token.as_bytes())
    {
        return Err(IpcError::Unauthorized);
    }
    if req.profile_id.trim().is_empty() {
        return Err(IpcError::InvalidRequest("profile_id fehlt".to_string()));
    }
    if req.text.trim().is_empty() {
        return Err(IpcError::InvalidRequest("text fehlt".to_string()));
    }
    if req.text.len() > IPC_MAX_TEXT_BYTES {
        return Err(IpcError::InvalidRequest(format!(
            "text überschreitet {IPC_MAX_TEXT_BYTES} Bytes"
        )));
    }
    if req.text.contains('\0') {
        return Err(IpcError::InvalidRequest("text enthält NUL".to_string()));
    }
    Ok(())
}

pub fn encode_frame(payload: &[u8], max_bytes: usize) -> Result<Vec<u8>, IpcError> {
    if payload.is_empty() {
        return Err(IpcError::EmptyFrame);
    }
    if payload.len() > max_bytes {
        return Err(IpcError::FrameTooLarge(payload.len()));
    }
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

pub fn decode_frame(bytes: &[u8], max_bytes: usize) -> Result<Vec<u8>, IpcError> {
    if bytes.len() < 4 {
        return Err(IpcError::TruncatedFrame);
    }
    let len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if len == 0 {
        return Err(IpcError::EmptyFrame);
    }
    if len > max_bytes {
        return Err(IpcError::FrameTooLarge(len));
    }
    if bytes.len() != 4 + len {
        return Err(IpcError::TruncatedFrame);
    }
    Ok(bytes[4..].to_vec())
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> Result<(), IpcError> {
    let frame = encode_frame(payload, IPC_MAX_FRAME_BYTES)?;
    writer
        .write_all(&frame)
        .await
        .map_err(|e| IpcError::Io(e.to_string()))?;
    writer.flush().await.map_err(|e| IpcError::Io(e.to_string()))
}

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, IpcError> {
    let mut header = [0u8; 4];
    reader
        .read_exact(&mut header)
        .await
        .map_err(|e| IpcError::Io(e.to_string()))?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 {
        return Err(IpcError::EmptyFrame);
    }
    if len > IPC_MAX_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge(len));
    }
    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(|_| IpcError::TruncatedFrame)?;
    Ok(payload)
}

/// Windows Named-Pipe-Server für genau eine Anfrage/Antwort.
/// Produktiv muss zusätzlich eine explizite DACL (nur angemeldeter Benutzer) gesetzt
/// und der Token per CSPRNG erzeugt werden; der Prototyp prüft Token + Framing + Validierung.
#[cfg(windows)]
pub mod named_pipe {
    use super::*;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, ServerOptions};

    fn io_err(e: std::io::Error) -> IpcError {
        IpcError::Io(e.to_string())
    }

    pub async fn serve_once<F>(
        pipe_name: &str,
        expected_token: &str,
        policy: &IpcSecurityPolicy,
        handler: F,
    ) -> Result<(), IpcError>
    where
        F: FnOnce(&OmniVoiceIpcRequest) -> Result<String, IpcError> + Send + 'static,
    {
        if policy.pipe_name != pipe_name {
            return Err(IpcError::InvalidPolicy(
                "Pipe-Name stimmt nicht mit Richtlinie überein".to_string(),
            ));
        }
        policy.validate()?;
        let mut stream = ServerOptions::new()
            .first_pipe_instance(true)
            .create(pipe_name)
            .map_err(io_err)?;
        stream.connect().await.map_err(io_err)?;
        let payload = read_frame(&mut stream).await?;
        let request: OmniVoiceIpcRequest =
            serde_json::from_slice(&payload).map_err(|e| IpcError::MalformedJson(e.to_string()))?;
        let response = match authorize_ipc_request(&request, expected_token, policy)
            .and_then(|_| handler(&request))
        {
            Ok(text) => OmniVoiceIpcResponse {
                ok: true,
                error: None,
                payload: Some(text),
            },
            Err(err) => OmniVoiceIpcResponse {
                ok: false,
                error: Some(err.to_string()),
                payload: None,
            },
        };
        let bytes = serde_json::to_vec(&response).map_err(|e| IpcError::Io(e.to_string()))?;
        write_frame(&mut stream, &bytes).await?;
        let _ = stream.shutdown().await;
        Ok(())
    }

    pub async fn connect_with_retry(
        pipe_name: &str,
        attempts: usize,
    ) -> Result<NamedPipeClient, IpcError> {
        let mut last_err = None;
        for _ in 0..attempts.max(1) {
            match ClientOptions::new().open(pipe_name) {
                Ok(client) => return Ok(client),
                Err(e) => {
                    let retryable = e.kind() == std::io::ErrorKind::NotFound
                        || e.raw_os_error() == Some(231); // ERROR_PIPE_BUSY
                    last_err = Some(e);
                    if !retryable {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
        Err(IpcError::Io(
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "Verbindung fehlgeschlagen".to_string()),
        ))
    }
}

// --------------------------------------------------------------------------- //
// Upstream HTTP security assessment (verified against tts-server.h 040c8b3)
// --------------------------------------------------------------------------- //

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpstreamHttpAssessment {
    pub wildcard_cors: bool,
    pub authentication_required: bool,
    pub binds_loopback_default: bool,
    pub unauthenticated_voice_write_endpoints: bool,
}

impl UpstreamHttpAssessment {
    /// Quellenbefund: `Access-Control-Allow-Origin: *`, keine Authentifizierung,
    /// POST /v1/audio/voices + DELETE /v1/audio/voices/{name} ungeschützt,
    /// Standardbindung 127.0.0.1:8080, Body-Limit 32 MB.
    pub const fn omnivoice_cpp_040c8b3() -> Self {
        Self {
            wildcard_cors: true,
            authentication_required: false,
            binds_loopback_default: true,
            unauthenticated_voice_write_endpoints: true,
        }
    }

    pub fn safe_for_direct_browser_exposure(&self) -> bool {
        !self.wildcard_cors
            && self.authentication_required
            && !self.unauthenticated_voice_write_endpoints
    }
}

// --------------------------------------------------------------------------- //
// Barge-in / AEC-Schnittstelle
// --------------------------------------------------------------------------- //

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BargeInCompatibility {
    pub v05b_aec_compatible: bool,
    pub turn_cancel_first: bool,
    pub flush_audio_fifo_required: bool,
    pub hard_kill_isolated_worker_on_timeout: bool,
    pub fallback_after_first_chunk_allowed: bool,
}

pub fn barge_in_compatibility() -> BargeInCompatibility {
    BargeInCompatibility {
        v05b_aec_compatible: true,
        turn_cancel_first: true,
        flush_audio_fifo_required: true,
        hard_kill_isolated_worker_on_timeout: true,
        fallback_after_first_chunk_allowed: false,
    }
}

/// Pumpt Audio-Chunks mit kooperativer Cancellation (Barge-in). Zwischen den Chunks
/// liegt die reale Generierungs-/Zustelllücke; ein Cancel bricht sofort ab.
/// Bei OmniVoice liegt der erste Chunk erst nach kompletter Generierung vor, daher
/// ist der harte Prozess-Stopp der wirksame Barge-in-Pfad (PyTorch ~116 ms).
pub async fn pump_chunks_with_cancel(
    chunks: Vec<Vec<f32>>,
    cancel: &CancellationToken,
    gap: Duration,
) -> (Vec<Vec<f32>>, bool) {
    let mut delivered = Vec::new();
    for chunk in chunks {
        if cancel.is_cancelled() {
            return (delivered, true);
        }
        delivered.push(chunk);
        if gap.is_zero() {
            continue;
        }
        tokio::select! {
            _ = tokio::time::sleep(gap) => {}
            _ = cancel.cancelled() => return (delivered, true),
        }
    }
    (delivered, cancel.is_cancelled())
}

// --------------------------------------------------------------------------- //
// Resource Coordinator helper (Gaming-Unload)
// --------------------------------------------------------------------------- //

/// Lädt einen OmniVoice-Runtime-Provider über den bestehenden ResourceCoordinator
/// und liefert die ausgelösten Lade-/Entladeereignisse. `release("Gaming-Modus")`
/// gibt den VRAM frei, bevor ein Spiel gestartet wird.
pub fn acquire_runtime(
    coord: &mut ResourceCoordinator,
    runtime: OmniVoiceRuntime,
) -> Result<Vec<ResourceEvent>, ResourceError> {
    coord.acquire(runtime.provider_id(), runtime.vram_budget_mb())
}

pub fn default_local_budget() -> ResourceBudget {
    ResourceBudget {
        max_vram_mb: 10_240,
        reserve_mb: 1_600,
    }
}
