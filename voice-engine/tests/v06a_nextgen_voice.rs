use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ferrum_voice::nextgen_voice::{
    execute_with_fallback, fallback_allowed_after_audio_started, v06a_reference_providers, AudioChunk,
    ContentPrivacy, FallbackBoundary, Gender, LicenseClass, OnlineTerms, PlannedRoute, PreparedText,
    PrivacyDecision, PronunciationAdapter, ProviderCapabilities, ProviderDescriptor, ProviderError,
    ProviderKind, ResourceBudget, ResourceCoordinator, ResourceError, ResourceEvent, RouteError,
    RoutingPolicy, SynthesisRequest, TurnController, VoiceProfile, VoiceProvider, VoiceRouter,
};
use tokio_util::sync::CancellationToken;

fn router_default() -> VoiceRouter {
    let mut router = VoiceRouter::new(RoutingPolicy::default());
    for provider in v06a_reference_providers() {
        router.register_provider(provider);
    }
    router.set_fallback_providers(vec!["qwen17_local".to_string(), "voxcpm2_local".to_string()]);
    router
}

#[test]
fn local_is_default_and_offline() {
    let router = router_default();
    let plan = router
        .resolve(&SynthesisRequest::local("Guten Morgen, Robin."))
        .expect("local route");
    assert_eq!(plan.primary.provider_kind, ProviderKind::Local);
    assert_eq!(plan.primary.privacy_decision, PrivacyDecision::LocalOnly);
    assert!(!plan.primary.requires_network);
    assert!(plan.primary.profile.offline_capable);
    assert!(plan.fallbacks.iter().all(|r| r.provider_kind == ProviderKind::Local));
    assert_eq!(fallback_allowed_after_audio_started(), FallbackBoundary::AfterFirstAudioChunkBlocked);
}

#[test]
fn online_reference_is_never_selected_even_with_public_content() {
    let router = router_default();
    let req = SynthesisRequest::local("Öffentlicher Test")
        .with_preferred("online_cartesia_sonic36");
    let plan = router.resolve(&req).expect("falls back to local");
    assert_eq!(plan.primary.provider_kind, ProviderKind::Local);
    assert_eq!(plan.primary.profile.id, "qwen17_aiden");
}

#[test]
fn confidential_content_never_goes_online() {
    let router = router_default();
    let req = SynthesisRequest::local("Vertraulicher Systemstatus")
        .with_privacy(ContentPrivacy::Confidential)
        .with_preferred("online_cartesia_sonic36");
    let plan = router.resolve(&req).expect("local fallback");
    assert_eq!(plan.primary.provider_kind, ProviderKind::Local);
    assert!(plan
        .fallbacks
        .iter()
        .all(|route| route.provider_kind == ProviderKind::Local));
}

#[test]
fn local_only_and_internal_are_blocked_for_online() {
    for privacy in [ContentPrivacy::Internal, ContentPrivacy::Confidential, ContentPrivacy::LocalOnly] {
        assert!(!privacy.allows_online());
    }
    assert!(ContentPrivacy::Public.allows_online());
}

fn online_only_router(terms: OnlineTerms, allow_online: bool) -> VoiceRouter {
    let mut router = VoiceRouter::new(RoutingPolicy {
        allow_online,
        offline_only: false,
        commercial_only: false,
    });
    router.register_provider(ProviderDescriptor {
        id: "test_online".to_string(),
        kind: ProviderKind::Online,
        display_name: "Test Online".to_string(),
        online_terms: Some(terms),
        license_class: LicenseClass::CommercialAllowed,
        capabilities: ProviderCapabilities {
            streaming: true,
            abort_supported: true,
            chunk_ms: Some(100),
            requires_network: true,
            requires_credentials: true,
            supports_voice_design: false,
        },
        profiles: vec![VoiceProfile {
            id: "test_online_voice".to_string(),
            provider_id: "test_online".to_string(),
            display_name: "Test Online Voice".to_string(),
            gender: Gender::Neutral,
            language: "de".to_string(),
            sample_rate: 24_000,
            streaming: true,
            offline_capable: false,
            speed_supported: false,
            vram_mb: 0,
            pronunciation_engine: "test_online".to_string(),
            license: "test".to_string(),
            synthetic_voice: true,
        }],
    });
    router
}

#[test]
fn confidential_online_only_request_returns_privacy_block() {
    let router = online_only_router(OnlineTerms::Cleared, true);
    let req = SynthesisRequest {
        text: "Vertraulich".to_string(),
        privacy: ContentPrivacy::Confidential,
        preferred_profile: Some("test_online_voice".to_string()),
        allow_online: true,
        offline_only: false,
        commercial_only: false,
        speed: None,
    };
    match router.resolve(&req) {
        Err(RouteError::PrivacyBlocked { profile_id }) => assert_eq!(profile_id, "test_online_voice"),
        other => panic!("expected PrivacyBlocked, got {:?}", other),
    }
}

#[test]
fn offline_mode_blocks_cleared_online_provider() {
    let router = online_only_router(OnlineTerms::Cleared, true);
    let req = SynthesisRequest {
        text: "Öffentlich".to_string(),
        privacy: ContentPrivacy::Public,
        preferred_profile: Some("test_online_voice".to_string()),
        allow_online: true,
        offline_only: true,
        commercial_only: false,
        speed: None,
    };
    assert!(matches!(router.resolve(&req), Err(RouteError::OfflineOnly { .. })));
}

#[test]
fn cleared_online_provider_can_be_primary_with_local_fallback() {
    let mut router = router_default();
    router.set_policy(RoutingPolicy {
        allow_online: true,
        offline_only: false,
        commercial_only: false,
    });
    router.register_provider(ProviderDescriptor {
        id: "cleared_online".to_string(),
        kind: ProviderKind::Online,
        display_name: "Freigegebener Online-Test".to_string(),
        online_terms: Some(OnlineTerms::Cleared),
        license_class: LicenseClass::CommercialAllowed,
        capabilities: ProviderCapabilities {
            streaming: true,
            abort_supported: true,
            chunk_ms: Some(100),
            requires_network: true,
            requires_credentials: true,
            supports_voice_design: false,
        },
        profiles: vec![VoiceProfile {
            id: "cleared_online_voice".to_string(),
            provider_id: "cleared_online".to_string(),
            display_name: "Cleared Voice".to_string(),
            gender: Gender::Neutral,
            language: "de".to_string(),
            sample_rate: 24_000,
            streaming: true,
            offline_capable: false,
            speed_supported: false,
            vram_mb: 0,
            pronunciation_engine: "cleared_online".to_string(),
            license: "test".to_string(),
            synthetic_voice: true,
        }],
    });
    let req = SynthesisRequest {
        text: "Öffentlicher Test".to_string(),
        privacy: ContentPrivacy::Public,
        preferred_profile: Some("cleared_online_voice".to_string()),
        allow_online: true,
        offline_only: false,
        commercial_only: false,
        speed: None,
    };
    let plan = router.resolve(&req).expect("online route");
    assert_eq!(plan.primary.provider_kind, ProviderKind::Online);
    assert_eq!(plan.primary.privacy_decision, PrivacyDecision::OnlineAllowed);
    assert!(plan.primary.requires_credentials);
    assert_eq!(plan.fallbacks[0].provider_kind, ProviderKind::Local);
}

#[test]
fn no_online_without_explicit_allow_even_if_cleared() {
    let router = online_only_router(OnlineTerms::Cleared, false);
    let req = SynthesisRequest {
        text: "Öffentlich".to_string(),
        privacy: ContentPrivacy::Public,
        preferred_profile: Some("test_online_voice".to_string()),
        allow_online: true,
        offline_only: false,
        commercial_only: false,
        speed: None,
    };
    assert!(matches!(router.resolve(&req), Err(RouteError::NoRoute { .. })));
}

struct RecordingPronunciation {
    calls: Mutex<Vec<(String, String)>>,
}

impl PronunciationAdapter for RecordingPronunciation {
    fn prepare(&self, engine: &str, text: &str) -> Result<PreparedText, String> {
        self.calls
            .lock()
            .unwrap()
            .push((engine.to_string(), text.to_string()));
        Ok(PreparedText {
            engine: engine.to_string(),
            text: format!("[{engine}] {}", text.trim()),
        })
    }
}

#[test]
fn pronunciation_hook_is_provider_specific() {
    let adapter = Arc::new(RecordingPronunciation {
        calls: Mutex::new(Vec::new()),
    });
    struct SharedAdapter(Arc<RecordingPronunciation>);
    impl PronunciationAdapter for SharedAdapter {
        fn prepare(&self, engine: &str, text: &str) -> Result<PreparedText, String> {
            self.0.prepare(engine, text)
        }
    }
    let mut router = router_default();
    router = router.with_pronunciation(Box::new(SharedAdapter(adapter.clone())));
    let plan = router
        .resolve(&SynthesisRequest::local("Die Grafikkarte liegt bei 54 Grad.").with_preferred("voxcpm2_male"))
        .expect("vox route");
    assert_eq!(plan.primary.prepared.engine, "voxcpm2");
    assert_eq!(plan.primary.prepared.text, "[voxcpm2] Die Grafikkarte liegt bei 54 Grad.");
    let calls = adapter.calls.lock().unwrap();
    // Der Adapter wird für jede aufgelöste Route (primär + Fallbacks) aufgerufen.
    assert_eq!(calls.len(), 1 + plan.fallbacks.len());
    assert_eq!(calls[0].0, "voxcpm2");
}

#[test]
fn resource_coordinator_unloads_before_model_switch_and_enforces_budget() {
    let mut coord = ResourceCoordinator::new(ResourceBudget {
        max_vram_mb: 10_240,
        reserve_mb: 1_600,
    });
    assert_eq!(coord.usable_vram_mb(), 8_640);
    let events = coord.acquire("qwen17_local", 4_500).expect("qwen fits");
    assert!(matches!(events.as_slice(), [ResourceEvent::Loaded { .. }]));
    assert_eq!(coord.used_vram_mb(), 4_500);

    let events = coord.acquire("voxcpm2_local", 5_700).expect("vox fits");
    assert!(matches!(
        events.as_slice(),
        [ResourceEvent::Unloaded { provider_id, .. }, ResourceEvent::Loaded { .. }]
            if provider_id == "qwen17_local"
    ));
    assert_eq!(coord.loaded().unwrap().provider_id, "voxcpm2_local");
    assert_eq!(coord.used_vram_mb(), 5_700);

    // Too large for the 10 GB card: previous model must stay loaded.
    let err = coord.acquire("too_big", 9_000).unwrap_err();
    assert_eq!(
        err,
        ResourceError::BudgetExceeded {
            requested_mb: 9_000,
            usable_mb: 8_640
        }
    );
    assert_eq!(coord.loaded().unwrap().provider_id, "voxcpm2_local");

    let ev = coord.release("Voice Lab beendet").expect("release");
    assert!(matches!(ev, ResourceEvent::Unloaded { .. }));
    assert!(coord.loaded().is_none());
    assert_eq!(coord.used_vram_mb(), 0);
}

#[test]
fn barge_in_cancels_current_turn_but_not_next_turn() {
    let controller = TurnController::new();
    let turn1 = controller.begin_turn();
    assert_eq!(turn1.generation(), 1);
    assert!(!turn1.is_cancelled());
    controller.barge_in();
    assert!(turn1.is_cancelled());
    let turn2 = controller.begin_turn();
    assert_eq!(turn2.generation(), 2);
    assert!(!turn2.is_cancelled());
    assert!(turn1.is_cancelled());
}

struct FakeProvider {
    descriptor: ProviderDescriptor,
    fail: bool,
    started: AtomicUsize,
}

use std::sync::atomic::AtomicUsize;

#[async_trait]
impl VoiceProvider for FakeProvider {
    fn descriptor(&self) -> &ProviderDescriptor {
        &self.descriptor
    }

    async fn synthesize(
        &self,
        _profile: &VoiceProfile,
        _text: &str,
        cancel: CancellationToken,
    ) -> Result<Vec<AudioChunk>, ProviderError> {
        self.started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        if self.fail {
            return Err(ProviderError::Engine("vor erstem Chunk fehlgeschlagen".to_string()));
        }
        Ok(vec![AudioChunk {
            pcm: vec![0.0; 160],
            sample_rate: 24_000,
        }])
    }
}

fn fake_provider(id: &str, kind: ProviderKind, fail: bool) -> Arc<dyn VoiceProvider> {
    Arc::new(FakeProvider {
        descriptor: ProviderDescriptor {
            id: id.to_string(),
            kind,
            display_name: id.to_string(),
            online_terms: None,
            license_class: LicenseClass::CommercialAllowed,
            capabilities: ProviderCapabilities {
                streaming: true,
                abort_supported: true,
                chunk_ms: Some(160),
                requires_network: kind == ProviderKind::Online,
                requires_credentials: false,
                supports_voice_design: false,
            },
            profiles: Vec::new(),
        },
        fail,
        started: AtomicUsize::new(0),
    })
}

#[tokio::test]
async fn fallback_runs_before_first_chunk_and_stops_on_cancel() {
    let plan = PlannedRoute {
        provider_id: "primary_fail".to_string(),
        provider_kind: ProviderKind::Local,
        profile: VoiceProfile {
            id: "voice_a".to_string(),
            provider_id: "primary_fail".to_string(),
            display_name: "A".to_string(),
            gender: Gender::Neutral,
            language: "de".to_string(),
            sample_rate: 24_000,
            streaming: true,
            offline_capable: true,
            speed_supported: false,
            vram_mb: 100,
            pronunciation_engine: "test".to_string(),
            license: "test".to_string(),
            synthetic_voice: true,
        },
        privacy_decision: PrivacyDecision::LocalOnly,
        prepared: PreparedText {
            engine: "test".to_string(),
            text: "Test".to_string(),
        },
        requires_network: false,
        requires_credentials: false,
    };
    let fallback = PlannedRoute {
        provider_id: "fallback_ok".to_string(),
        ..plan.clone()
    };
    let route_plan = ferrum_voice::nextgen_voice::RoutePlan {
        primary: plan,
        fallbacks: vec![fallback],
    };
    let providers: Vec<Arc<dyn VoiceProvider>> = vec![
        fake_provider("primary_fail", ProviderKind::Local, true),
        fake_provider("fallback_ok", ProviderKind::Local, false),
    ];
    let controller = TurnController::new();
    let turn = controller.begin_turn();
    let (chosen, audio) = execute_with_fallback(&route_plan, &providers, &turn)
        .await
        .expect("fallback works");
    assert_eq!(chosen, "fallback_ok");
    assert_eq!(audio.len(), 1);

    // Barge-in before execution cancels cleanly without touching providers.
    let controller2 = TurnController::new();
    let turn2 = controller2.begin_turn();
    controller2.barge_in();
    assert_eq!(
        execute_with_fallback(&route_plan, &providers, &turn2).await,
        Err(ProviderError::Cancelled)
    );
}
