//! V06A-HF01 – Tests für den isolierten OmniVoice-Architekturprototyp.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ferrum_voice::nextgen_voice::{
    v06a_reference_providers, LicenseClass, ProviderKind, ResourceBudget, ResourceCoordinator,
    ResourceEvent, RouteError, RoutingPolicy, SynthesisRequest, TurnController, VoiceRouter,
};
use ferrum_voice::omnivoice_provider::{
    acquire_runtime, authorize_ipc_request, barge_in_compatibility, cli_streaming_mode,
    decode_frame, default_local_budget, encode_frame, pump_chunks_with_cancel,
    validate_clone_authorization, v06a_hf01_omnivoice_providers, with_omnivoice_design_profiles,
    AbortMode, CloneAuthorization, IpcError, IpcSecurityPolicy, OmniVoiceIpcRequest,
    OmniVoiceQuant, OmniVoiceRuntime, PlanError, StreamingMode, UpstreamHttpAssessment,
    DESIGN_INSTRUCT, IPC_MAX_FRAME_BYTES, IPC_MAX_TEXT_BYTES, LICENSES_OMNIVOICE,
    OMNIVOICE_CLONE_PROFILE_ID, OMNIVOICE_DESIGN_PROFILE_ID, OMNIVOICE_GGUF_BF16_PROVIDER_ID,
    OMNIVOICE_GGUF_PROVIDER_ID, OMNIVOICE_PYTORCH_PROVIDER_ID,
};

fn router_with_omnivoice() -> VoiceRouter {
    let mut router = VoiceRouter::new(RoutingPolicy::default());
    let omnivoice = v06a_hf01_omnivoice_providers();
    // Design-Profil auf den GGUF-Provider aufsetzen (austauschbare Profile).
    let mut merged = Vec::new();
    for mut provider in v06a_reference_providers() {
        merged.push(provider.clone());
        if provider.id == OMNIVOICE_GGUF_PROVIDER_ID {
            provider.profiles.push(
                omnivoice
                    .iter()
                    .find(|p| p.id == OMNIVOICE_GGUF_PROVIDER_ID)
                    .and_then(|p| p.profiles.iter().find(|prof| prof.id == OMNIVOICE_CLONE_PROFILE_ID))
                    .cloned()
                    .map(|prof| {
                        let mut design = prof;
                        design.id = OMNIVOICE_DESIGN_PROFILE_ID.to_string();
                        design.display_name = "Voice Design – mittelalter Mann, tiefe Stimme".to_string();
                        design.synthetic_voice = true;
                        design
                    })
                    .unwrap(),
            );
            merged.push(provider);
        } else {
            for p in &omnivoice {
                if p.id == provider.id {
                    merged.push(p.clone());
                }
            }
        }
    }
    // Q4/Q8/BF16 sowie PyTorch-Provider ergänzen, die in v06a_reference_providers fehlen.
    for p in &omnivoice {
        if !merged.iter().any(|m| m.id == p.id) {
            merged.push(p.clone());
        } else if let Some(existing) = merged.iter_mut().find(|m| m.id == p.id) {
            for prof in &p.profiles {
                if !existing.profiles.iter().any(|ep| ep.id == prof.id) {
                    existing.profiles.push(prof.clone());
                }
            }
        }
    }
    let merged = with_omnivoice_design_profiles(merged);
    for provider in merged {
        router.register_provider(provider);
    }
    router.set_fallback_providers(vec!["qwen17_local".to_string(), "voxcpm2_local".to_string()]);
    router
}

#[test]
fn omnivoice_providers_are_noncommercial_and_swappable() {
    let providers = v06a_hf01_omnivoice_providers();
    assert!(providers.len() >= 5);
    for provider in &providers {
        assert_eq!(provider.kind, ProviderKind::Local);
        assert_eq!(provider.license_class, LicenseClass::NonCommercial);
        assert!(!provider.capabilities.streaming, "kein echtes inkrementelles Streaming");
        assert!(provider.capabilities.supports_voice_design);
        assert!(!provider.capabilities.requires_network);
        for profile in &provider.profiles {
            assert!(profile.license.contains("CC-BY-NC"));
            assert_eq!(profile.license, LICENSES_OMNIVOICE);
            assert_eq!(profile.sample_rate, 24_000);
            assert!(!profile.streaming);
            assert!(profile.offline_capable);
        }
    }
    let clone = providers
        .iter()
        .flat_map(|p| p.profiles.iter())
        .find(|p| p.id == OMNIVOICE_CLONE_PROFILE_ID)
        .expect("clone profile");
    assert!(!clone.synthetic_voice);
    let merged = with_omnivoice_design_profiles(providers);
    let design = merged
        .iter()
        .flat_map(|p| p.profiles.iter())
        .find(|p| p.id == OMNIVOICE_DESIGN_PROFILE_ID)
        .expect("design profile");
    assert!(design.synthetic_voice);
    assert!(!design.id.is_empty());
    assert_eq!(DESIGN_INSTRUCT, "middle-aged, low pitch");
}

#[test]
fn router_routes_preferred_clone_profile_and_exposes_license() {
    let router = router_with_omnivoice();
    let req = SynthesisRequest::local("Guten Morgen, Robin.").with_preferred(OMNIVOICE_CLONE_PROFILE_ID);
    let plan = router.resolve(&req).expect("omnivoice clone route");
    assert_eq!(plan.primary.provider_id, OMNIVOICE_GGUF_PROVIDER_ID);
    assert_eq!(plan.primary.profile.id, OMNIVOICE_CLONE_PROFILE_ID);
    assert!(!plan.primary.requires_network);
    assert!(!plan.primary.requires_credentials);
    let provider = v06a_hf01_omnivoice_providers()
        .into_iter()
        .find(|p| p.id == OMNIVOICE_GGUF_PROVIDER_ID)
        .unwrap();
    assert_eq!(provider.license_class, LicenseClass::NonCommercial);
}

#[test]
fn commercial_only_policy_blocks_omnivoice_and_falls_back_to_commercial_provider() {
    let router = router_with_omnivoice();
    let req = SynthesisRequest::local("Test für kommerzielle Nutzung")
        .with_preferred(OMNIVOICE_CLONE_PROFILE_ID)
        .with_commercial_only(true);
    let plan = router.resolve(&req).expect("commercial fallback");
    assert_eq!(plan.primary.provider_id, "qwen17_local");
    assert_eq!(plan.primary.profile.id, "qwen17_aiden");
    assert!(plan
        .fallbacks
        .iter()
        .all(|r| r.provider_id != OMNIVOICE_GGUF_PROVIDER_ID
            && r.provider_id != OMNIVOICE_PYTORCH_PROVIDER_ID
            && !r.profile.id.starts_with("omnivoice_")));

    // Ohne kommerziell nutzbaren Provider bleibt nur der Blockierungsgrund.
    let mut only_omni = VoiceRouter::new(RoutingPolicy {
        allow_online: false,
        offline_only: true,
        commercial_only: true,
    });
    for p in v06a_hf01_omnivoice_providers() {
        only_omni.register_provider(p);
    }
    let req2 = SynthesisRequest::local("Nur OmniVoice").with_preferred(OMNIVOICE_CLONE_PROFILE_ID);
    match only_omni.resolve(&req2) {
        Err(RouteError::NoRoute { blocked }) => {
            assert!(blocked.iter().any(|b| b.code == "NON_COMMERCIAL_LICENSE"));
        }
        other => panic!("expected NoRoute, got {:?}", other),
    }
}

#[test]
fn commercial_only_policy_allows_qwen_and_voxcpm() {
    let mut router = router_with_omnivoice();
    router.set_policy(RoutingPolicy {
        allow_online: false,
        offline_only: true,
        commercial_only: true,
    });
    let qwen = router
        .resolve(&SynthesisRequest::local("Hallo").with_preferred("qwen17_serena"))
        .expect("qwen commercial");
    assert_eq!(qwen.primary.provider_id, "qwen17_local");
    let vox = router
        .resolve(&SynthesisRequest::local("Hallo").with_preferred("voxcpm2_male"))
        .expect("vox commercial");
    assert_eq!(vox.primary.provider_id, "voxcpm2_local");
}

#[test]
fn clone_authorization_enforces_reference_limits_and_consent() {
    let ok = CloneAuthorization {
        profile_id: "profile01".to_string(),
        reference_wav: PathBuf::from("C:/Users/USERNAME/.ferrum/v06a_hf01/reference/own_voice_ref15.wav"),
        reference_text: "Metal Leute, was geht ab?".to_string(),
        reference_duration_ms: 15_400,
        consent_basis: "eigene Aufnahme, VoiceStudio-Profil profile01".to_string(),
    };
    assert!(validate_clone_authorization(&ok).is_ok());

    let mut too_long = ok.clone();
    too_long.reference_duration_ms = 25_980;
    assert!(validate_clone_authorization(&too_long)
        .unwrap_err()
        .contains("20 s"));

    let mut third_party = ok.clone();
    third_party.consent_basis = "fremde Aufnahme (Dritter)".to_string();
    assert!(validate_clone_authorization(&third_party).is_err());

    let mut webm = ok.clone();
    webm.reference_wav = PathBuf::from("C:/temp/voice.webm");
    assert!(validate_clone_authorization(&webm).is_err());

    let mut relative = ok.clone();
    relative.reference_wav = PathBuf::from("own_voice_ref15.wav");
    assert!(validate_clone_authorization(&relative).is_err());

    let mut no_consent = ok;
    no_consent.consent_basis = " ".to_string();
    assert!(validate_clone_authorization(&no_consent).is_err());
}

#[test]
fn framing_roundtrip_and_limits() {
    let payload = br#"{"auth_token":"1234567890abcdef","profile_id":"p","text":"Hallo"}"#;
    let framed = encode_frame(payload, IPC_MAX_FRAME_BYTES).expect("frame");
    assert_eq!(&framed[..4], &(payload.len() as u32).to_be_bytes());
    assert_eq!(decode_frame(&framed, IPC_MAX_FRAME_BYTES).unwrap(), payload);
    assert_eq!(encode_frame(b"", IPC_MAX_FRAME_BYTES), Err(IpcError::EmptyFrame));
    assert!(matches!(
        encode_frame(&vec![1u8; 10], 8),
        Err(IpcError::FrameTooLarge(10))
    ));
    let mut oversized = vec![0u8; 4];
    oversized[3] = 200;
    assert!(matches!(
        decode_frame(&oversized, 100),
        Err(IpcError::FrameTooLarge(200))
    ));
    assert_eq!(decode_frame(&[0, 0, 1], 100), Err(IpcError::TruncatedFrame));
    assert_eq!(decode_frame(&[0, 0, 0, 1], 100), Err(IpcError::TruncatedFrame));
}

#[test]
fn ipc_policy_and_token_authentication() {
    let policy = IpcSecurityPolicy::named_pipe(r"\\.\pipe\ferrum-omnivoice-v06a-hf01");
    assert!(policy.validate().is_ok());
    let token = "correct-horse-battery-staple"; // >= 16 Zeichen
    let req = OmniVoiceIpcRequest {
        auth_token: token.to_string(),
        profile_id: OMNIVOICE_CLONE_PROFILE_ID.to_string(),
        text: "Guten Morgen, Robin.".to_string(),
    };
    assert!(authorize_ipc_request(&req, token, &policy).is_ok());

    let mut wrong = req.clone();
    wrong.auth_token = "wrong-token-1234567890".to_string();
    assert_eq!(
        authorize_ipc_request(&wrong, token, &policy),
        Err(IpcError::Unauthorized)
    );

    let mut empty_text = req.clone();
    empty_text.text = "   ".to_string();
    assert!(matches!(
        authorize_ipc_request(&empty_text, token, &policy),
        Err(IpcError::InvalidRequest(_))
    ));

    let mut too_long = req.clone();
    too_long.text = "x".repeat(IPC_MAX_TEXT_BYTES + 1);
    assert!(matches!(
        authorize_ipc_request(&too_long, token, &policy),
        Err(IpcError::InvalidRequest(_))
    ));

    // Schwacher Token wird abgelehnt.
    assert!(matches!(
        authorize_ipc_request(&req, "short", &policy),
        Err(IpcError::InvalidPolicy(_))
    ));

    // Unzulässige Richtlinien: Wildcard-CORS/HTTP-UI-Exposition oder fehlende Auth.
    let mut unsafe_cors = policy.clone();
    unsafe_cors.allow_wildcard_cors = true;
    assert!(matches!(unsafe_cors.validate(), Err(IpcError::InvalidPolicy(_))));
    let mut unsafe_ui = policy.clone();
    unsafe_ui.expose_http_to_ui = true;
    assert!(matches!(unsafe_ui.validate(), Err(IpcError::InvalidPolicy(_))));
    let mut no_auth = policy.clone();
    no_auth.require_auth_token = false;
    assert!(matches!(no_auth.validate(), Err(IpcError::InvalidPolicy(_))));
    let bad_pipe = IpcSecurityPolicy::named_pipe("tcp://127.0.0.1:8080");
    assert!(matches!(bad_pipe.validate(), Err(IpcError::InvalidPolicy(_))));
}

#[test]
fn process_plan_is_isolated_loopback_and_does_not_pass_text_on_argv() {
    let py = PathBuf::from("C:/VoiceStudio/.venv/Scripts/python.exe");
    let bin = PathBuf::from("C:/Users/USERNAME/.ferrum/v06a_hf01/omnivoice-cpp");
    let models = PathBuf::from("C:/Users/USERNAME/.ferrum/models/v06a-hf01/gguf");
    let secret_text = "Guten Morgen, Robin.";

    let torch = OmniVoiceRuntime::PytorchCudaFp16
        .process_plan(&py, &bin, &models, 0)
        .expect("plan ignores port for pytorch");
    assert!(!torch.uses_shell);
    assert!(!torch.text_on_command_line);
    assert!(torch.program.ends_with("python.exe"));
    assert!(torch.args.iter().any(|a| a == "--device") && torch.args.iter().any(|a| a == "cuda"));
    assert!(torch.args.iter().any(|a| a == "--dtype") && torch.args.iter().any(|a| a == "float16"));
    assert!(torch.env.iter().any(|(k, v)| k == "HF_HUB_OFFLINE" && v == "1"));
    assert!(torch.env.iter().any(|(k, v)| k == "TORCH_COMPILE_DISABLE" && v == "1"));
    assert!(!torch.args.iter().any(|a| a.contains(secret_text)));

    for (runtime, backend, base, codec) in [
        (
            OmniVoiceRuntime::GgufVulkan(OmniVoiceQuant::Q4Km),
            "Vulkan0",
            "omnivoice-base-Q4_K_M.gguf",
            "omnivoice-tokenizer-Q4_K_M.gguf",
        ),
        (
            OmniVoiceRuntime::GgufVulkan(OmniVoiceQuant::Q8Zero),
            "Vulkan0",
            "omnivoice-base-Q8_0.gguf",
            "omnivoice-tokenizer-Q8_0.gguf",
        ),
        (
            OmniVoiceRuntime::GgufVulkan(OmniVoiceQuant::Bf16),
            "Vulkan0",
            "omnivoice-base-BF16.gguf",
            "omnivoice-tokenizer-BF16.gguf",
        ),
        (
            OmniVoiceRuntime::GgufCpu(OmniVoiceQuant::Q4Km),
            "CPU",
            "omnivoice-base-Q4_K_M.gguf",
            "omnivoice-tokenizer-Q4_K_M.gguf",
        ),
    ] {
        let plan = runtime.process_plan(&py, &bin, &models, 18_080).expect("gguf plan");
        assert!(!plan.uses_shell);
        assert!(!plan.text_on_command_line);
        assert!(plan.program.ends_with("tts-server-windows-x86_64.exe"));
        assert!(plan.args.iter().any(|a| a == "127.0.0.1"));
        assert!(plan.args.windows(2).any(|w| w == ["--port", "18080"]));
        assert!(plan.args.iter().any(|a| a.ends_with(base)));
        assert!(plan.args.iter().any(|a| a.ends_with(codec)));
        assert!(plan.env.contains(&("GGML_BACKEND".to_string(), backend.to_string())));
        assert!(!plan.args.iter().any(|a| a.contains(secret_text)));
    }

    assert_eq!(
        OmniVoiceRuntime::GgufVulkan(OmniVoiceQuant::Q4Km).process_plan(&py, &bin, &models, 0),
        Err(PlanError::InvalidPort(0))
    );
    assert!(matches!(
        OmniVoiceRuntime::GgufVulkan(OmniVoiceQuant::Q4Km).process_plan(&py, &PathBuf::new(), &models, 18080),
        Err(PlanError::EmptyPath("binary_dir"))
    ));
}

#[test]
fn streaming_and_abort_classification_is_honest() {
    let torch = OmniVoiceRuntime::PytorchCudaFp16;
    assert_eq!(torch.streaming_mode(), StreamingMode::FullUtterance);
    assert_eq!(torch.abort_mode(), AbortMode::ProcessKill);
    assert!(!torch.streaming_mode().is_incremental());
    assert!(torch.streaming_mode().first_audio_equals_full_generation());

    let q4 = OmniVoiceRuntime::GgufVulkan(OmniVoiceQuant::Q4Km);
    assert_eq!(q4.streaming_mode(), StreamingMode::HttpChunkedTailOnly);
    assert_eq!(q4.abort_mode(), AbortMode::DisconnectThenWait);
    assert!(!q4.streaming_mode().is_incremental());
    assert!(q4.streaming_mode().first_audio_equals_full_generation());

    let cli = cli_streaming_mode();
    assert_eq!(cli, StreamingMode::SentenceWavStdout);
    assert!(!cli.is_incremental());
    assert!(!cli.first_audio_equals_full_generation());
}

#[tokio::test]
async fn barge_in_cancels_chunk_pump_and_next_turn_stays_clean() {
    let compat = barge_in_compatibility();
    assert!(compat.v05b_aec_compatible);
    assert!(compat.turn_cancel_first);
    assert!(compat.flush_audio_fifo_required);
    assert!(compat.hard_kill_isolated_worker_on_timeout);
    assert!(!compat.fallback_after_first_chunk_allowed);

    let controller = TurnController::new();
    let turn = controller.begin_turn();
    let chunks = vec![vec![0.1f32; 160]; 8];
    let token = turn.token();
    let pump = tokio::spawn(async move {
        pump_chunks_with_cancel(chunks, &token, Duration::from_millis(15)).await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    controller.barge_in();
    let (delivered, cancelled) = pump.await.expect("pump task");
    assert!(cancelled, "Barge-in muss den Chunk-Pump abbrechen");
    assert!(delivered.len() < 8, "nicht alle Chunks dürfen nach Barge-in ankommen");
    let next = controller.begin_turn();
    assert!(!next.is_cancelled());
    let (next_delivered, next_cancelled) = pump_chunks_with_cancel(
        vec![vec![0.2f32; 160]; 2],
        &next.token(),
        Duration::ZERO,
    )
    .await;
    assert!(!next_cancelled);
    assert_eq!(next_delivered.len(), 2);
}

#[test]
fn upstream_http_with_wildcard_cors_and_no_auth_is_not_directly_exposed() {
    let assessment = UpstreamHttpAssessment::omnivoice_cpp_040c8b3();
    assert!(assessment.wildcard_cors);
    assert!(!assessment.authentication_required);
    assert!(assessment.binds_loopback_default);
    assert!(assessment.unauthenticated_voice_write_endpoints);
    assert!(!assessment.safe_for_direct_browser_exposure());
    let policy = IpcSecurityPolicy::named_pipe(r"\\.\pipe\ferrum-omnivoice-v06a-hf01");
    assert!(!policy.allow_wildcard_cors);
    assert!(!policy.expose_http_to_ui);
}

#[test]
fn resource_coordinator_switches_and_unloads_on_gaming() {
    let mut coord = ResourceCoordinator::new(default_local_budget());
    assert_eq!(coord.usable_vram_mb(), 8_640);

    // PyTorch CUDA laden (Budget 2600 MB), dann Wechsel auf GGUF Q8.
    let events = acquire_runtime(&mut coord, OmniVoiceRuntime::PytorchCudaFp16).expect("torch fits");
    assert!(matches!(events.as_slice(), [ResourceEvent::Loaded { .. }]));
    assert_eq!(coord.used_vram_mb(), 2_600);

    let events = acquire_runtime(&mut coord, OmniVoiceRuntime::GgufVulkan(OmniVoiceQuant::Q8Zero))
        .expect("q8 fits");
    assert!(matches!(
        events.as_slice(),
        [ResourceEvent::Unloaded { provider_id, .. }, ResourceEvent::Loaded { .. }]
            if provider_id == OMNIVOICE_PYTORCH_PROVIDER_ID
    ));
    assert_eq!(coord.loaded().unwrap().provider_id, "omnivoice_gguf_q8_local");
    assert_eq!(coord.used_vram_mb(), 1_000);

    // CPU-Fallback braucht keinen VRAM und entlädt das GPU-Modell.
    let events = acquire_runtime(&mut coord, OmniVoiceRuntime::GgufCpu(OmniVoiceQuant::Q4Km))
        .expect("cpu fits");
    assert!(matches!(
        events.as_slice(),
        [ResourceEvent::Unloaded { .. }, ResourceEvent::Loaded { vram_mb: 0, .. }]
    ));
    assert_eq!(coord.used_vram_mb(), 0);

    // GPU-Modell laden und für Gaming vollständig entladen.
    acquire_runtime(&mut coord, OmniVoiceRuntime::GgufVulkan(OmniVoiceQuant::Bf16)).expect("bf16 fits");
    let released = coord.release("Gaming-Modus").expect("gaming unload");
    assert!(matches!(
        released,
        ResourceEvent::Unloaded { provider_id, reason, .. }
            if provider_id == OMNIVOICE_GGUF_BF16_PROVIDER_ID && reason == "Gaming-Modus"
    ));
    assert!(coord.loaded().is_none());
    assert_eq!(coord.used_vram_mb(), 0);
    assert!(matches!(
        coord.acquire("too_big", 9_000),
        Err(ferrum_voice::nextgen_voice::ResourceError::BudgetExceeded { .. })
    ));
    let _ = ResourceBudget {
        max_vram_mb: 10_240,
        reserve_mb: 1_600,
    };
}

#[cfg(windows)]
mod named_pipe_tests {
    use super::*;
    use ferrum_voice::omnivoice_provider::named_pipe::{connect_with_retry, serve_once};
    use ferrum_voice::omnivoice_provider::{read_frame, write_frame, OmniVoiceIpcResponse};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_pipe(tag: &str) -> String {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        format!(
            r"\\.\pipe\ferrum-omnivoice-v06a-hf01-{tag}-{}-{}",
            std::process::id(),
            n
        )
    }

    async fn roundtrip(pipe: &str, sent_token: &str, server_token: &str) -> OmniVoiceIpcResponse {
        let policy = IpcSecurityPolicy::named_pipe(pipe);
        let pipe_owned = pipe.to_string();
        let server_token_owned = server_token.to_string();
        let server_policy = policy.clone();
        let server = tokio::spawn(async move {
            serve_once(&pipe_owned, &server_token_owned, &server_policy, |req| {
                Ok(format!("received:{}", req.text))
            })
            .await
        });
        let mut client = connect_with_retry(pipe, 200).await.expect("pipe connect");
        let req = OmniVoiceIpcRequest {
            auth_token: sent_token.to_string(),
            profile_id: OMNIVOICE_CLONE_PROFILE_ID.to_string(),
            text: "Guten Morgen, Robin.".to_string(),
        };
        let payload = serde_json::to_vec(&req).unwrap();
        write_frame(&mut client, &payload).await.expect("write request");
        let response_bytes = read_frame(&mut client).await.expect("read response");
        let response: OmniVoiceIpcResponse = serde_json::from_slice(&response_bytes).unwrap();
        server.await.expect("server task").expect("server ok");
        response
    }

    #[tokio::test]
    async fn named_pipe_roundtrip_with_token_auth() {
        let pipe = unique_pipe("ok");
        let token = "v06a-hf01-token-1234567890";
        let response = roundtrip(&pipe, token, token).await;
        assert!(response.ok);
        assert_eq!(response.payload.as_deref(), Some("received:Guten Morgen, Robin."));
        assert!(response.error.is_none());
    }

    #[tokio::test]
    async fn named_pipe_rejects_missing_or_wrong_token() {
        let pipe = unique_pipe("unauth");
        let response = roundtrip(&pipe, "wrong-token-1234567890", "v06a-hf01-token-1234567890").await;
        assert!(!response.ok);
        assert!(response
            .error
            .as_deref()
            .unwrap_or("")
            .to_lowercase()
            .contains("authentifizierung"));
        assert!(response.payload.is_none());
    }
}
