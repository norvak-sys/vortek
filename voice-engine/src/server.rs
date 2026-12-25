use crate::engine::{EngineHandle, EngineStatus, VoiceEvent, VoiceMode, VoiceState, VOICE_PROTO, VOICE_VERSION};
use crate::error::{VoiceError, VoiceResult};
use crate::pronunciation::{self, CorrectionDraft, CustomPronunciationEntry};
use crate::speech_intel::PronDictionary;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Query, Request, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, ORIGIN, VARY};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::stream;
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinHandle;

#[derive(Clone)]
pub struct AppState {
    pub engine: EngineHandle,
    pub token: String,
    pub allowed_origins: Vec<String>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn error_response(status: StatusCode, err: &VoiceError) -> Response {
    let body = json!({
        "error": {
            "code": err.code,
            "message": err.message,
            "retryable": err.retryable,
        }
    });
    (status, Json(body)).into_response()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn auth_middleware(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let provided = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer ").or_else(|| value.strip_prefix("bearer ")))
        .map(|s| s.trim().to_string());
    match provided {
        Some(token) if constant_time_eq(token.as_bytes(), state.token.as_bytes()) => next.run(req).await,
        _ => {
            let mut response = error_response(
                StatusCode::UNAUTHORIZED,
                &VoiceError::new("unauthorized", "Bearer-Token fehlt oder ist ungueltig"),
            );
            response
                .headers_mut()
                .insert("www-authenticate", HeaderValue::from_static("Bearer realm=\"ferrum-voice\""));
            response
        }
    }
}

async fn cors_middleware(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let origin = req
        .headers()
        .get(ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let allowed = origin
        .as_deref()
        .map(|o| state.allowed_origins.iter().any(|a| a == o))
        .unwrap_or(false);
    let is_preflight = req.method() == Method::OPTIONS;

    if is_preflight {
        if !allowed {
            return error_response(
                StatusCode::FORBIDDEN,
                &VoiceError::new("origin_not_allowed", "Origin ist fuer die Voice-Engine nicht freigegeben"),
            );
        }
        let mut response = StatusCode::NO_CONTENT.into_response();
        let headers = response.headers_mut();
        if let Some(o) = &origin {
            if let Ok(value) = HeaderValue::from_str(o) {
                headers.insert("access-control-allow-origin", value);
            }
        }
        headers.insert(VARY, HeaderValue::from_static("Origin"));
        headers.insert(
            "access-control-allow-methods",
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        headers.insert(
            "access-control-allow-headers",
            HeaderValue::from_static("Authorization, Content-Type, Accept"),
        );
        headers.insert("access-control-max-age", HeaderValue::from_static("600"));
        return response;
    }

    let mut response = next.run(req).await;
    if allowed {
        let headers = response.headers_mut();
        if let Some(o) = &origin {
            if let Ok(value) = HeaderValue::from_str(o) {
                headers.insert("access-control-allow-origin", value);
            }
        }
        headers.insert(VARY, HeaderValue::from_static("Origin"));
        headers.insert(
            HeaderName::from_static("access-control-allow-private-network"),
            HeaderValue::from_static("true"),
        );
    }
    response
}



async fn wait_for_status<F: Fn(&EngineStatus) -> bool>(
    engine: &EngineHandle,
    predicate: F,
    timeout: Duration,
) -> EngineStatus {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let status = engine.status();
        if predicate(&status) || tokio::time::Instant::now() >= deadline {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn health(State(state): State<AppState>) -> Json<Value> {
    let status = state.engine.refresh_status().await;
    Json(json!({
        // HF01: health reflects real component state. A dead sidecar or a
        // disconnected audio device makes ok=false (status="degraded").
        "ok": status.healthy,
        "healthy": status.healthy,
        "status": if status.healthy { "ok" } else { "degraded" },
        "service": "ferrum-voice",
        "component_id": "ferrum-voice",
        "product": "ferrum",
        "version": VOICE_VERSION,
        "proto": VOICE_PROTO,
        "protocol": VOICE_PROTO,
        "state": status.state,
        "echo": status.echo,
        "conversation_state": {
            "state": status.state,
            "turn_id": status.turn_id,
            "mode": status.mode,
        },
        "mode": status.mode,
        "providers": {
            "stt": status.stt,
            "tts": status.tts,
            "brain": status.brain,
        },
        "input": status.input,
        "output": status.output,
        "components": status.components,
        "diagLogPath": status.diag_log_path,
        "mock": status.stt.mock || status.tts.mock || status.brain.mock,
    }))
}

async fn ui_asset(content_type: &'static str, body: &'static str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, content_type)
        .header(CACHE_CONTROL, "no-store")
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn ui_index() -> Response {
    ui_asset("text/html; charset=utf-8", include_str!("../web/index.html")).await
}

async fn ui_app_js() -> Response {
    ui_asset("application/javascript; charset=utf-8", include_str!("../web/app.js")).await
}

async fn ui_style_css() -> Response {
    ui_asset("text/css; charset=utf-8", include_str!("../web/style.css")).await
}

async fn status(State(state): State<AppState>) -> Json<Value> {
    let status = state.engine.refresh_status().await;
    Json(serde_json::to_value(status).unwrap_or(Value::Null))
}

/// V04D: TTS routing and performance diagnostics (voice profile, engine,
/// allowed engines, VRAM guard state, Qwen load state, fallback reason).
async fn performance_get(State(state): State<AppState>) -> Json<Value> {
    let status = state.engine.status();
    Json(json!({
        "ok": true,
        "performance": status.performance,
        "tts": status.tts,
        "turnCount": status.turn_count,
        "ttsUnloadSupported": true,
    }))
}

/// GPU residency (RD01): release only this process's TTS models, never during speech.
async fn residency_unload(State(state): State<AppState>) -> Response {
    match state.engine.release_tts().await {
        Ok(Some(unloaded)) => Json(json!({ "ok": true, "unloaded": unloaded })).into_response(),
        Ok(None) => (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "unloaded": false, "reason": "tts_busy" })),
        )
            .into_response(),
        Err(err) => error_response(StatusCode::SERVICE_UNAVAILABLE, &err),
    }
}

async fn devices(State(state): State<AppState>) -> Json<Value> {
    let status = state.engine.status();
    match crate::audio_io::list_audio_devices() {
        Ok(value) => Json(json!({
            "available": true,
            "backend": value.get("backend").cloned().unwrap_or(Value::Null),
            "inputs": value.get("inputs").cloned().unwrap_or_else(|| json!([])),
            "outputs": value.get("outputs").cloned().unwrap_or_else(|| json!([])),
            "defaultInput": value.get("defaultInput").cloned().unwrap_or(Value::Null),
            "defaultOutput": value.get("defaultOutput").cloned().unwrap_or(Value::Null),
            "defaultPolicy": value.get("defaultPolicy").cloned().unwrap_or(Value::Null),
            "configuredInput": status.settings.persisted.input_device,
            "configuredOutput": status.settings.persisted.output_device,
            "activeInput": status.input,
            "activeOutput": status.output,
            "hotSwitch": true,
        })),
        Err(err) => Json(json!({
            "available": false,
            "backend": "unavailable",
            "inputs": [],
            "outputs": [],
            "activeInput": status.input,
            "activeOutput": status.output,
            "error": { "code": err.code, "message": err.message },
        })),
    }
}

type SseStream = Pin<Box<dyn futures_util::Stream<Item = Result<Event, Infallible>> + Send>>;

fn snapshot_event(st: &crate::engine::EngineStatus) -> VoiceEvent {
    VoiceEvent {
        proto: VOICE_PROTO.to_string(),
        kind: "voice.snapshot".to_string(),
        seq: st.seq,
        ts_ms: now_ms(),
        data: serde_json::to_value(st).unwrap_or(Value::Null),
    }
}

fn sse_item(ev: VoiceEvent) -> Result<Event, Infallible> {
    let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".to_string());
    Ok(Event::default().event(ev.kind).data(data))
}

async fn events(State(state): State<AppState>) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let engine = state.engine.clone();
    // CA07-D4B: capture subscription boundary and serialized snapshot state
    // atomically under the broadcast lock. The snapshot state includes every
    // event with seq <= snapshot.seq and no state from later events; every
    // buffered event after it is delivered with seq > snapshot.seq, so actual
    // event loss during initial connection shows up as a real seq gap.
    let (rx, initial) = engine.subscribe_with_snapshot();
    let stream = stream::unfold(
        (Some(initial), rx, engine),
        |(mut initial, mut rx, engine)| async move {
            if let Some(st) = initial.take() {
                return Some((sse_item(snapshot_event(&st)), (None, rx, engine)));
            }
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        return Some((sse_item(ev), (None, rx, engine)));
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let st = engine.status();
                        return Some((sse_item(snapshot_event(&st)), (None, rx, engine)));
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    );
    let stream: SseStream = Box::pin(stream);
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    )
}

#[derive(Debug, Deserialize)]
struct PttBody {
    pressed: bool,
}

async fn ptt(State(state): State<AppState>, Json(body): Json<PttBody>) -> Response {
    if body.pressed {
        let current = state.engine.status();
        if current.muted {
            return error_response(
                StatusCode::CONFLICT,
                &VoiceError::new("muted", "Mikrofon ist stummgeschaltet – zuerst Stummschaltung aufheben"),
            );
        }
        if matches!(current.mode, crate::engine::VoiceMode::Offline) {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &VoiceError::offline("Offline-Modus: Push-to-Talk ist deaktiviert"),
            );
        }
    }
    match state.engine.ptt(body.pressed).await {
        Ok(()) => {
            let pressed = body.pressed;
            let status = wait_for_status(
                &state.engine,
                |s| s.ptt_down == pressed,
                Duration::from_millis(400),
            )
            .await;
            Json(json!({ "ok": true, "pressed": pressed, "status": status })).into_response()
        }
        Err(err) => error_response(StatusCode::SERVICE_UNAVAILABLE, &err),
    }
}

#[derive(Debug, Deserialize)]
struct EnabledBody {
    enabled: bool,
}

async fn listen(State(state): State<AppState>, Json(body): Json<EnabledBody>) -> Response {
    match state.engine.set_hands_free(body.enabled).await {
        Ok(()) => {
            let enabled = body.enabled;
            let status = wait_for_status(
                &state.engine,
                |s| s.hands_free == enabled,
                Duration::from_millis(400),
            )
            .await;
            Json(json!({ "ok": true, "enabled": enabled, "status": status })).into_response()
        }
        Err(err) => error_response(StatusCode::SERVICE_UNAVAILABLE, &err),
    }
}

async fn wake(State(state): State<AppState>, Json(body): Json<EnabledBody>) -> Response {
    match state.engine.set_wake_word(body.enabled).await {
        Ok(()) => {
            let enabled = body.enabled;
            let status = wait_for_status(
                &state.engine,
                |s| s.wake_word == enabled,
                Duration::from_millis(400),
            )
            .await;
            Json(json!({ "ok": true, "enabled": enabled, "status": status })).into_response()
        }
        Err(err) => error_response(StatusCode::SERVICE_UNAVAILABLE, &err),
    }
}

#[derive(Debug, Deserialize)]
struct ModeBody {
    mode: String,
}

async fn mode(State(state): State<AppState>, Json(body): Json<ModeBody>) -> Response {
    let Some(mode) = VoiceMode::parse(&body.mode) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            &VoiceError::new("invalid_mode", "mode muss normal, gaming oder offline sein"),
        );
    };
    match state.engine.set_mode(mode).await {
        Ok(()) => {
            let status = wait_for_status(
                &state.engine,
                |s| s.mode == mode,
                Duration::from_millis(400),
            )
            .await;
            Json(json!({ "ok": true, "mode": mode.as_str(), "status": status })).into_response()
        }
        Err(err) => error_response(StatusCode::SERVICE_UNAVAILABLE, &err),
    }
}

async fn interrupt(State(state): State<AppState>) -> Response {
    match state.engine.interrupt().await {
        Ok(()) => Json(json!({ "ok": true, "status": state.engine.status() })).into_response(),
        Err(err) => error_response(StatusCode::SERVICE_UNAVAILABLE, &err),
    }
}

#[derive(Debug, Deserialize)]
struct AskBody {
    text: String,
}

/// V05B: injected text turn through the full routing/chunker/TTS pipeline (no
/// microphone or STT). Clearly marked as API text input in the transcript/provider.
async fn ask(State(state): State<AppState>, Json(body): Json<AskBody>) -> Response {
    let text = body.text.trim().to_string();
    if text.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            &VoiceError::new("invalid_text", "text darf nicht leer sein"),
        );
    }
    if text.chars().count() > 2000 {
        return error_response(
            StatusCode::BAD_REQUEST,
            &VoiceError::new("invalid_text", "text darf hoechstens 2000 Zeichen enthalten"),
        );
    }
    match state.engine.ask_text(text).await {
        Ok(()) => Json(json!({ "ok": true, "accepted": true, "status": state.engine.status() })).into_response(),
        Err(err) => error_response(StatusCode::SERVICE_UNAVAILABLE, &err),
    }
}

#[derive(Debug, Deserialize)]
struct MutedBody {
    muted: bool,
}

async fn mute(State(state): State<AppState>, Json(body): Json<MutedBody>) -> Response {
    match state.engine.set_muted(body.muted).await {
        Ok(()) => {
            let muted = body.muted;
            let status = wait_for_status(&state.engine, |s| s.muted == muted, Duration::from_millis(500)).await;
            Json(json!({ "ok": true, "muted": muted, "status": status })).into_response()
        }
        Err(err) => error_response(StatusCode::SERVICE_UNAVAILABLE, &err),
    }
}

async fn settings_get(State(state): State<AppState>) -> Json<Value> {
    let status = state.engine.status();
    Json(json!({
        "ok": true,
        "settings": status.settings,
        "defaultVoiceProfile": pronunciation::default_voice_profile(),
        "voiceId": status.voice_id,
        "wake": status.wake,
        "devices": {
            "input": status.input,
            "output": status.output,
        },
        "voice": status.tts,
    }))
}

fn patch_applied(view: &crate::settings::SettingsView, patch: &crate::settings::SettingsPatch) -> bool {
    if let Some(v) = patch.tts_speed {
        if (view.tts_speed - v).abs() > 1e-4 {
            return false;
        }
    }
    if let Some(v) = patch.volume {
        if (view.volume - v).abs() > 1e-4 {
            return false;
        }
    }
    if let Some(v) = patch.wake_sensitivity {
        if (view.wake_sensitivity - v).abs() > 1e-4 {
            return false;
        }
    }
    if let Some(v) = patch.followup_ms {
        if view.followup_ms != v {
            return false;
        }
    }
    if let Some(v) = patch.hands_free {
        if view.hands_free != v {
            return false;
        }
    }
    if let Some(v) = patch.wake_word {
        if view.wake_word != v {
            return false;
        }
    }
    if let Some(v) = patch.muted {
        if view.muted != v {
            return false;
        }
    }
    if let Some(v) = patch.voice_id_enabled {
        if view.voice_id_enabled != v {
            return false;
        }
    }
    if let Some(v) = patch.voice_id_threshold {
        if (view.voice_id_threshold - v).abs() > 1e-4 {
            return false;
        }
    }
    if let Some(v) = &patch.wake_engine {
        if &view.wake_engine != v {
            return false;
        }
    }
    if let Some(v) = &patch.wake_phrases {
        let cleaned: Vec<String> = v.iter().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect();
        if !cleaned.is_empty() && view.wake_phrases != cleaned {
            return false;
        }
    }
    if let Some(v) = &patch.voice_profile {
        if &view.voice_profile != v {
            return false;
        }
    }
    if let Some(v) = &patch.performance_profile {
        if &view.performance_profile != v {
            return false;
        }
    }
    if let Some(v) = &patch.echo_mode {
        if &view.echo_mode != v {
            return false;
        }
    }
    if let Some(v) = patch.echo_cancellation {
        if view.echo_cancellation != v {
            return false;
        }
    }
    if let Some(v) = patch.echo_half_duplex {
        if view.echo_half_duplex != v {
            return false;
        }
    }
    if let Some(v) = patch.echo_residual_margin_db {
        if (view.echo_residual_margin_db - v).abs() > 1e-4 {
            return false;
        }
    }
    if let Some(map) = &patch.voice_speeds {
        for (k, v) in map {
            match view.voice_speeds.get(k) {
                Some(current) if (current - v).abs() <= 1e-4 => {}
                _ => return false,
            }
        }
        if view.voice_speeds.len() != map.len() {
            return false;
        }
    }
    if let Some(v) = patch.sentence_pause_ms {
        if view.sentence_pause_ms != v {
            return false;
        }
    }
    if let Some(entries) = &patch.pronunciation_entries {
        if &view.pronunciation_entries != entries {
            return false;
        }
    }
    true
}

async fn settings_post(State(state): State<AppState>, body: Result<Json<crate::settings::SettingsPatch>, axum::extract::rejection::JsonRejection>) -> Response {
    let Json(patch) = match body {
        Ok(v) => v,
        Err(rej) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &VoiceError::new("invalid_settings", format!("Einstellungen nicht lesbar: {rej}")),
            );
        }
    };
    if let Err(err) = patch.validate() {
        return error_response(StatusCode::BAD_REQUEST, &err);
    }
    // HF01: device changes are hot-swapped live; no restart is required.
    if let Err(err) = state.engine.update_settings(patch.clone()).await {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, &err);
    }
    // V06B: profile/performance switches can unload a GPU worker and warm the
    // CPU fallback. Wait up to 6 s so the response reflects the applied state
    // instead of returning the previous profile after the old 800 ms cap.
    let wait_ms = if patch.voice_profile.is_some() || patch.performance_profile.is_some() { 6000 } else { 800 };
    let status = wait_for_status(&state.engine, |s| patch_applied(&s.settings, &patch), Duration::from_millis(wait_ms)).await;
    Json(json!({
        "ok": true,
        "restartRequired": false,
        "settings": status.settings,
        "status": status,
    }))
    .into_response()
}

async fn reset_voice_settings(State(state): State<AppState>) -> Response {
    if let Err(err) = state.engine.reset_voice_settings().await {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, &err);
    }
    let default_profile = pronunciation::default_voice_profile();
    let status = wait_for_status(
        &state.engine,
        |s| {
            s.settings.voice_profile == default_profile
                && s.settings.sentence_pause_ms == pronunciation::DEFAULT_SENTENCE_PAUSE_MS
                && s.settings.pronunciation_entries.is_empty()
                && s.settings.voice_speeds.is_empty()
        },
        Duration::from_millis(1200),
    )
    .await;
    Json(json!({
        "ok": true,
        "reset": true,
        "settings": status.settings,
        "status": status,
    }))
    .into_response()
}

fn dictionary_for_status(status: &EngineStatus) -> PronDictionary {
    let path = status
        .performance
        .as_ref()
        .and_then(|p| p.get("speechDictionary"))
        .and_then(|v| v.as_str())
        .map(std::path::PathBuf::from);
    // Only the configured file. A path into the build tree would put it into the binary and let an
    // installed, signed engine read a file outside its release.
    match path {
        Some(p) => PronDictionary::load(&p),   // a missing file leaves the built-in entries
        None => PronDictionary::builtin(),
    }
}

async fn pronunciation_get(State(state): State<AppState>) -> Json<Value> {
    let status = state.engine.status();
    let builtin: Vec<Value> = pronunciation::BUILTIN_VOCABULARY
        .iter()
        .map(|e| {
            json!({
                "term": e.term,
                "language": e.language,
                "ipa_kokoro": e.ipa_kokoro,
                "ipa_kokoro_en": e.ipa_kokoro_en,
                "text_kokoro": e.text_kokoro,
                "text_pocket": e.text_pocket,
            })
        })
        .collect();
    Json(json!({
        "ok": true,
        "engines": ["kokoro", "pocket", "piper", "general"],
        "voiceProfile": status.settings.voice_profile,
        "defaultVoiceProfile": pronunciation::default_voice_profile(),
        "builtinCount": builtin.len(),
        "builtin": builtin,
        "custom": status.settings.pronunciation_entries,
        "kokoroIpaSymbols": pronunciation::KOKORO_IPA_SYMBOLS.chars().count(),
        "markersPolicy": "(en)/(de)-Code-Switch-Marker werden vor der Engine entfernt; direkte IPA-Segmente nur aus dem Kokoro-Vokabular, sonst Text-Fallback.",
    }))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PreviewBody {
    text: String,
    #[serde(alias = "voice_profile")]
    voice_profile: Option<String>,
}

#[derive(Debug, Deserialize)]
struct VoicePreviewBody {
    text: String,
    #[serde(alias = "voice_profile", alias = "voiceProfile")]
    voice_profile: Option<String>,
    #[serde(alias = "performance_profile", alias = "performanceProfile")]
    performance_profile: Option<String>,
}

async fn voice_preview(
    State(state): State<AppState>,
    body: Result<Json<VoicePreviewBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(v) => v,
        Err(rej) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &VoiceError::new("invalid_preview", format!("Vorschau-Anfrage nicht lesbar: {rej}")),
            )
        }
    };
    if body.text.trim().is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            &VoiceError::new("invalid_preview", "text darf nicht leer sein"),
        );
    }
    if body.text.chars().count() > 400 {
        return error_response(
            StatusCode::BAD_REQUEST,
            &VoiceError::new("invalid_preview", "text zu lang (max 400 Zeichen)"),
        );
    }
    let profile = body.voice_profile.unwrap_or_default();
    let perf = body.performance_profile.unwrap_or_default();
    if !profile.is_empty()
        && profile != "auto"
        && !crate::voice_profiles::is_known_profile_or_auto(&profile)
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            &VoiceError::new("invalid_profile", format!("unbekanntes Stimmprofil: {profile}")),
        );
    }
    match state.engine.preview_tts(&body.text, &profile, &perf).await {
        Ok(audio) => {
            let mut hex = String::with_capacity(audio.samples.len() * 4);
            for s in &audio.samples {
                let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                // Little-endian PCM16 bytes, standard for WAV/bytes.fromhex on the client.
                for b in v.to_le_bytes() {
                    hex.push_str(&format!("{:02x}", b));
                }
            }
            Json(json!({
                "ok": true,
                "sampleRate": audio.sample_rate,
                "durationMs": audio.duration_ms,
                "latencyMs": audio.latency_ms,
                "provider": audio.provider,
                "pcm16Hex": hex,
            }))
            .into_response()
        }
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err),
    }
}

async fn pronunciation_preview(
    State(state): State<AppState>,
    body: Result<Json<PreviewBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(v) => v,
        Err(rej) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &VoiceError::new("invalid_preview", format!("Vorschau-Anfrage nicht lesbar: {rej}")),
            )
        }
    };
    if body.text.trim().is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            &VoiceError::new("invalid_preview", "text darf nicht leer sein"),
        );
    }
    if body.text.chars().count() > 1200 {
        return error_response(
            StatusCode::BAD_REQUEST,
            &VoiceError::new("invalid_preview", "text zu lang (max 1200 Zeichen)"),
        );
    }
    let status = state.engine.status();
    let requested = body
        .voice_profile
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| status.settings.voice_profile.clone());
    if requested != "auto" && !crate::voice_profiles::is_known_profile_or_auto(&requested) {
        return error_response(
            StatusCode::BAD_REQUEST,
            &VoiceError::new("invalid_profile", format!("unbekanntes Stimmprofil: {requested}")),
        );
    }
    let resolved_profile = if requested == "auto" {
        status
            .performance
            .as_ref()
            .and_then(|p| p.get("voiceProfile"))
            .and_then(|v| v.as_str())
            .unwrap_or("thorsten")
            .to_string()
    } else {
        requested.clone()
    };
    let engine = pronunciation::profile_engine(&resolved_profile);
    let dict = dictionary_for_status(&status);
    let plan = pronunciation::plan(
        &body.text,
        engine,
        &dict,
        &status.settings.pronunciation_entries,
    );
    let speed = status
        .settings
        .voice_speeds
        .get(&resolved_profile)
        .copied()
        .unwrap_or(status.settings.tts_speed);
    Json(json!({
        "ok": true,
        "plan": plan,
        "voiceProfile": resolved_profile,
        "requestedProfile": requested,
        "engine": engine,
        "speed": speed,
        "speedSupported": engine != "pocket",
        "sentencePauseMs": status.settings.sentence_pause_ms,
        "speedNote": if engine == "pocket" { "Pocket TTS 6L bietet keinen Tempo-Parameter; der Wert wird gespeichert, wirkt aber nur bei Kokoro/Piper/Canora/Qwen3." } else { "" },
    }))
    .into_response()
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CorrectionBody {
    utterance: String,
    term: Option<String>,
    ipa_kokoro: Option<String>,
    #[serde(alias = "ipa")]
    ipa: Option<String>,
    text_kokoro: Option<String>,
    text_pocket: Option<String>,
    text_general: Option<String>,
}

async fn pronunciation_correction_candidate(
    State(_state): State<AppState>,
    Json(body): Json<CorrectionBody>,
) -> Response {
    let draft = CorrectionDraft {
        term: body.term,
        ipa_kokoro: body.ipa_kokoro.or(body.ipa),
        text_kokoro: body.text_kokoro,
        text_pocket: body.text_pocket,
        text_general: body.text_general,
    };
    let candidate = pronunciation::correction_candidate(&body.utterance, Some(draft));
    Json(json!({
        "ok": true,
        "candidate": candidate,
        "applied": false,
        "requiresConfirmation": true,
    }))
    .into_response()
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CorrectionApplyBody {
    confirm: bool,
    entry: Option<CustomPronunciationEntry>,
    candidate: Option<pronunciation::CorrectionCandidate>,
}

async fn pronunciation_correction_apply(
    State(state): State<AppState>,
    body: Result<Json<CorrectionApplyBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(v) => v,
        Err(rej) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &VoiceError::new("invalid_correction", format!("Korrektur nicht lesbar: {rej}")),
            )
        }
    };
    if !body.confirm {
        return error_response(
            StatusCode::BAD_REQUEST,
            &VoiceError::new(
                "confirmation_required",
                "Aussprachekorrektur wird nur mit expliziter Bestaetigung (confirm=true) angewendet",
            ),
        );
    }
    let entry = body
        .entry
        .or_else(|| body.candidate.and_then(|c| c.suggested_entry));
    let Some(entry) = entry else {
        return error_response(
            StatusCode::BAD_REQUEST,
            &VoiceError::new("missing_entry", "Korrektur braucht einen geprueften Woerterbucheintrag"),
        );
    };
    let valid = match pronunciation::validate_entry(&entry) {
        Ok(v) => v,
        Err(err) => {
            return error_response(StatusCode::BAD_REQUEST, &VoiceError::new("invalid_entry", err))
        }
    };
    let status = state.engine.status();
    let mut entries = status.settings.pronunciation_entries.clone();
    if let Some(existing) = entries
        .iter_mut()
        .find(|e| e.term.eq_ignore_ascii_case(&valid.term))
    {
        *existing = valid.clone();
    } else {
        entries.push(valid.clone());
    }
    if let Err(err) = pronunciation::validate_custom_entries(&entries) {
        return error_response(StatusCode::BAD_REQUEST, &VoiceError::new("invalid_entry", err));
    }
    let patch = crate::settings::SettingsPatch {
        pronunciation_entries: Some(entries),
        ..crate::settings::SettingsPatch::default()
    };
    if let Err(err) = patch.validate() {
        return error_response(StatusCode::BAD_REQUEST, &err);
    }
    if let Err(err) = state.engine.update_settings(patch.clone()).await {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, &err);
    }
    let waited = wait_for_status(
        &state.engine,
        |s| patch_applied(&s.settings, &patch),
        Duration::from_millis(900),
    )
    .await;
    Json(json!({
        "ok": true,
        "applied": true,
        "explicit": true,
        "entry": valid,
        "count": waited.settings.pronunciation_entries.len(),
        "settings": waited.settings,
    }))
    .into_response()
}

fn voiceid_error_state(status: &EngineStatus) -> Option<Response> {
    if status.muted {
        return Some(error_response(
            StatusCode::CONFLICT,
            &VoiceError::new("muted", "Mikrofon ist stummgeschaltet – zuerst Stummschaltung aufheben"),
        ));
    }
    if !status.voice_id.available {
        return Some(error_response(
            StatusCode::CONFLICT,
            &VoiceError::new(
                "voiceid_unavailable",
                "Voice-ID ist nicht verfuegbar (lokaler Sidecar und Modell noetig)",
            ),
        ));
    }
    None
}

async fn voiceid_get(State(state): State<AppState>) -> Json<Value> {
    let status = state.engine.status();
    Json(json!({ "ok": true, "voiceId": status.voice_id }))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct EnrollBody {
    #[serde(rename = "durationMs")]
    duration_ms: Option<u32>,
    /// V04C: explicit consent is required to store a local voice embedding.
    consent: bool,
}

async fn voiceid_enroll(State(state): State<AppState>, body: Option<Json<EnrollBody>>) -> Response {
    let status = state.engine.status();
    if let Some(resp) = voiceid_error_state(&status) {
        return resp;
    }
    let parsed = body.map(|b| b.0).unwrap_or_default();
    let duration_ms = parsed.duration_ms.unwrap_or(0);
    if !parsed.consent {
        return error_response(
            StatusCode::BAD_REQUEST,
            &VoiceError::new(
                "voiceid_consent_required",
                "Voice-ID verlangt ausdrueckliche Zustimmung (consent=true); nur lokales Komfortmerkmal, keine Sicherheitsauthentifizierung",
            ),
        );
    }
    match state.engine.enroll_voice_id_consent(duration_ms, true).await {
        Ok(()) => {
            let waited = wait_for_status(
                &state.engine,
                |s| s.listen_mode == "enroll" || s.state == crate::engine::VoiceState::Offline,
                Duration::from_millis(600),
            )
            .await;
            Json(json!({ "ok": true, "enrolling": true, "status": waited })).into_response()
        }
        Err(err) => error_response(StatusCode::SERVICE_UNAVAILABLE, &err),
    }
}

async fn voiceid_delete(State(state): State<AppState>) -> Response {
    match state.engine.delete_voice_id().await {
        Ok(()) => {
            let status = wait_for_status(
                &state.engine,
                |s| !s.voice_id.enrolled,
                Duration::from_millis(3_000),
            )
            .await;
            Json(json!({ "ok": true, "voiceId": status.voice_id })).into_response()
        }
        Err(err) => error_response(StatusCode::SERVICE_UNAVAILABLE, &err),
    }
}

/// V06B-HF02: opt-in live acoustic diagnostics (JSONL + optional PCM WAVs).
async fn diagnostics_get(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "diagnostics": state.engine.live_diagnostics().status(),
    }))
}

async fn diagnostics_post(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    let diag = state.engine.live_diagnostics();
    if action == "stop" || body.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
        let status = diag.stop();
        return Json(json!({ "ok": true, "diagnostics": status })).into_response();
    }
    let wants_start = action == "start" || body.get("enabled").and_then(|v| v.as_bool()) == Some(true);
    if !wants_start {
        return error_response(
            StatusCode::BAD_REQUEST,
            &VoiceError::new("bad_request", "diagnostics: action=start|stop oder enabled=true|false angeben"),
        );
    }
    let duration_s = body.get("duration_s").and_then(|v| v.as_u64()).unwrap_or(60);
    let pcm = body.get("pcm").and_then(|v| v.as_bool()).unwrap_or(false);
    let status = state.engine.status();
    let meta = json!({
        "audioInput": status.input,
        "audioOutput": status.output,
        "echo": status.echo,
        "mode": status.mode,
        "healthy": status.healthy,
        "diagLogPath": status.diag_log_path,
        "engineVersion": VOICE_VERSION,
        "scope": "local-only; bounded session; raw PCM optional and off by default",
    });
    let started = diag.start(duration_s, pcm, meta);
    if started.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        Json(json!({ "ok": true, "diagnostics": started })).into_response()
    } else {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &VoiceError::new("diagnostics_error", started.get("error").and_then(|v| v.as_str()).unwrap_or("Diagnose konnte nicht starten")),
        )
    }
}

// ------------------------------------------------------- V06C-EARLY calibration
// The calibration/test endpoints are additive and never touch echo protection
// fields. All requests require JSON bodies and the usual Bearer auth.

fn calibration_error_response(err: &VoiceError) -> Response {
    let status = match err.code.as_str() {
        "calib_busy"
        | "calib_session_active"
        | "calib_step_running"
        | "calib_invalid_phase"
        | "calib_aec_inactive"
        | "device_changed"
        | "calib_no_session" => StatusCode::CONFLICT,
        "calib_confirm_required"
        | "calib_persist_not_opted_in"
        | "calib_fixture_missing"
        | "calib_fixture_invalid"
        | "calib_consent_required"
        | "calib_store_unavailable"
        | "calib_invalid_json"
        | "calib_invalid_action"
        | "calib_invalid_target"
        | "calib_invalid_scope"
        | "calib_invalid_adopt_step"
        | "calib_invalid_preset"
        | "calib_invalid_source" => StatusCode::BAD_REQUEST,
        "calib_timeout" => StatusCode::GATEWAY_TIMEOUT,
        "engine_stopped" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error_response(status, err)
}

fn calibration_json_rejection(rej: JsonRejection) -> Response {
    let status = if rej.status() == StatusCode::UNSUPPORTED_MEDIA_TYPE {
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    } else {
        StatusCode::BAD_REQUEST
    };
    error_response(
        status,
        &VoiceError::new("calib_invalid_json", format!("JSON-Anfrage nicht lesbar: {rej}")),
    )
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CalibrationStartBody {
    consent: bool,
    #[serde(alias = "saveOptIn")]
    save_opt_in: bool,
    #[serde(alias = "useStandardPhrases")]
    use_standard_phrases: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct CalibrationStepBody {
    action: String,
}

#[derive(Debug, Deserialize)]
struct CalibrationApplyBody {
    target: String,
    #[serde(default, alias = "adoptSteps")]
    adopt_steps: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CalibrationConfirmBody {
    confirm: bool,
}

#[derive(Debug, Deserialize)]
struct CalibrationResetBody {
    scope: String,
    #[serde(default)]
    confirm: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AcousticStartBody {
    preset: String,
    source: String,
}

fn calibration_ok(state: &AppState, value: Value) -> Response {
    let _ = value;
    Json(json!({ "ok": true, "calibration": state.engine.calibration_snapshot() })).into_response()
}

async fn calibration_get(State(state): State<AppState>) -> Json<Value> {
    Json(json!({ "ok": true, "calibration": state.engine.calibration_snapshot() }))
}

async fn calibration_start(
    State(state): State<AppState>,
    body: Result<Json<CalibrationStartBody>, JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(v) => v,
        Err(rej) => return calibration_json_rejection(rej),
    };
    match state
        .engine
        .calibration_start(body.consent, body.save_opt_in, body.use_standard_phrases)
        .await
    {
        Ok(value) => calibration_ok(&state, value),
        Err(err) => calibration_error_response(&err),
    }
}

async fn calibration_step(
    State(state): State<AppState>,
    body: Result<Json<CalibrationStepBody>, JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(v) => v,
        Err(rej) => return calibration_json_rejection(rej),
    };
    match state.engine.calibration_step(&body.action).await {
        Ok(value) => calibration_ok(&state, value),
        Err(err) => calibration_error_response(&err),
    }
}

async fn calibration_apply(
    State(state): State<AppState>,
    body: Result<Json<CalibrationApplyBody>, JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(v) => v,
        Err(rej) => return calibration_json_rejection(rej),
    };
    match state
        .engine
        .calibration_apply_selected(&body.target, body.adopt_steps)
        .await
    {
        Ok(value) => calibration_ok(&state, value),
        Err(err) => calibration_error_response(&err),
    }
}

async fn calibration_delete_session(State(state): State<AppState>) -> Response {
    match state.engine.calibration_delete_session().await {
        Ok(value) => calibration_ok(&state, value),
        Err(err) => calibration_error_response(&err),
    }
}

async fn calibration_delete_profile(
    State(state): State<AppState>,
    Query(query): Query<CalibrationConfirmBody>,
    body: Option<Json<CalibrationConfirmBody>>,
) -> Response {
    let confirm = body.map(|Json(b)| b.confirm).unwrap_or(false) || query.confirm;
    match state.engine.calibration_delete_profile(confirm).await {
        Ok(value) => calibration_ok(&state, value),
        Err(err) => calibration_error_response(&err),
    }
}

async fn calibration_reset(
    State(state): State<AppState>,
    body: Result<Json<CalibrationResetBody>, JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(v) => v,
        Err(rej) => return calibration_json_rejection(rej),
    };
    match state.engine.calibration_reset(&body.scope, body.confirm).await {
        Ok(value) => calibration_ok(&state, value),
        Err(err) => calibration_error_response(&err),
    }
}

async fn acoustic_start(
    State(state): State<AppState>,
    body: Result<Json<AcousticStartBody>, JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(v) => v,
        Err(rej) => return calibration_json_rejection(rej),
    };
    let source = if body.source.is_empty() { "tts" } else { body.source.as_str() };
    match state.engine.acoustic_start(&body.preset, source).await {
        Ok(value) => calibration_ok(&state, value),
        Err(err) => calibration_error_response(&err),
    }
}

async fn acoustic_abort(State(state): State<AppState>) -> Response {
    match state.engine.acoustic_abort().await {
        Ok(value) => calibration_ok(&state, value),
        Err(err) => calibration_error_response(&err),
    }
}

async fn fallback() -> Response {
    error_response(StatusCode::NOT_FOUND, &VoiceError::new("not_found", "unbekannter Endpunkt"))
}

pub fn build_router(state: AppState) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/v1/voice/status", get(status))
        .route("/v1/voice/diagnostics", get(diagnostics_get).post(diagnostics_post))
        .route("/v1/voice/performance", get(performance_get))
        .route("/v1/voice/residency/unload", post(residency_unload))
        .route("/v1/voice/events", get(events))
        .route("/v1/voice/devices", get(devices).post(settings_post))
        .route("/v1/voice/ptt", post(ptt))
        .route("/v1/voice/listen", post(listen))
        .route("/v1/voice/wake", post(wake))
        .route("/v1/voice/mode", post(mode))
        .route("/v1/voice/interrupt", post(interrupt))
        .route("/v1/voice/ask", post(ask))
        .route("/v1/voice/mute", post(mute))
        .route("/v1/voice/settings", get(settings_get).post(settings_post))
        .route("/v1/voice/settings/reset", post(reset_voice_settings))
        .route("/v1/voice/pronunciation", get(pronunciation_get))
        .route("/v1/voice/pronunciation/preview", post(pronunciation_preview))
        .route("/v1/voice/preview", post(voice_preview))
        .route("/v1/voice/pronunciation/correction/candidate", post(pronunciation_correction_candidate))
        .route("/v1/voice/pronunciation/correction/apply", post(pronunciation_correction_apply))
        .route("/v1/voice/voiceid", get(voiceid_get))
        .route("/v1/voice/voiceid/enroll", post(voiceid_enroll))
        .route("/v1/voice/voiceid/delete", post(voiceid_delete))
        // V06C-EARLY: Interactive Voice Calibration Center + acoustic test.
        .route("/v1/voice/calibration", get(calibration_get))
        .route("/v1/voice/calibration/session", post(calibration_start).delete(calibration_delete_session))
        .route("/v1/voice/calibration/session/step", post(calibration_step))
        .route("/v1/voice/calibration/session/apply", post(calibration_apply))
        .route("/v1/voice/calibration/profile", delete(calibration_delete_profile))
        .route("/v1/voice/calibration/reset", post(calibration_reset))
        .route("/v1/voice/calibration/acoustic-test", post(acoustic_start))
        .route("/v1/voice/calibration/acoustic-test/abort", post(acoustic_abort))
        .fallback(fallback)
        .layer(axum::middleware::from_fn_with_state(state.clone(), auth_middleware))
        .layer(axum::middleware::from_fn_with_state(state.clone(), cors_middleware))
        .with_state(state);
    // HF01: local live dashboard (static assets only, loopback only, no auth
    // needed for the shell; all data endpoints stay Bearer-protected).
    let ui = Router::new()
        .route("/ui", get(ui_index))
        .route("/ui/", get(ui_index))
        .route("/ui/index.html", get(ui_index))
        .route("/ui/app.js", get(ui_app_js))
        .route("/ui/style.css", get(ui_style_css));
    api.merge(ui)
}

pub struct HttpServer {
    pub addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
}

impl HttpServer {
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), join).await;
        }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

pub async fn start_http_server(
    bind: &str,
    engine: EngineHandle,
    token: String,
    allowed_origins: Vec<String>,
) -> VoiceResult<HttpServer> {
    if token.len() < 16 {
        return Err(VoiceError::config(
            "Voice-Token fehlt oder ist kuerzer als 16 Zeichen (Env FERRUM_VOICE_TOKEN setzen)",
        ));
    }
    let addr: SocketAddr = bind
        .parse()
        .map_err(|_| VoiceError::config(format!("ungueltige Bind-Adresse: {bind}")))?;
    if !addr.ip().is_loopback() {
        return Err(VoiceError::config("Voice-Engine bindet nur an Loopback"));
    }
    let listener = TcpListener::bind(addr).await.map_err(|e| {
        VoiceError::config(format!("Port {bind} nicht belegbar: {e}"))
    })?;
    let local_addr = listener.local_addr().map_err(|e| VoiceError::config(format!("Adresse nicht lesbar: {e}")))?;
    let state = AppState {
        engine,
        token,
        allowed_origins,
    };
    let app = build_router(state);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let join = tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        });
        if let Err(err) = server.await {
            eprintln!("[ferrum-voice] HTTP-Server beendet mit Fehler: {err}");
        }
    });
    Ok(HttpServer {
        addr: local_addr,
        shutdown_tx: Some(shutdown_tx),
        join: Some(join),
    })
}

/// Helper for tests and status displays.
pub fn state_label(state: VoiceState) -> &'static str {
    state.as_str()
}

/// Device listing for the CLI; never fails, reports availability honestly.
pub fn list_audio_devices_or() -> Value {
    match crate::audio_io::list_audio_devices() {
        Ok(value) => {
            let mut merged = value.as_object().cloned().unwrap_or_default();
            merged.insert("available".to_string(), json!(true));
            merged.insert("devices".to_string(), value);
            Value::Object(merged)
        }
        Err(err) => json!({
            "available": false,
            "error": { "code": err.code, "message": err.message },
        }),
    }
}
