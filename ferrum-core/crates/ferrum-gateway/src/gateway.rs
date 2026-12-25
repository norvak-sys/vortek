//! HTTP surface, authentication, fallback and SSE framing.

use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_stream::stream;
use axum::{
    body::to_bytes,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{
        sse::{Event, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    approval::{ApprovalBroker, ApprovalError, ApprovalView},
    audit::AuditLogger,
    auth,
    config::{Config, RoutingMode},
    contract,
    error::{ConfigError, ProviderError},
    jarvis::{self, BridgeError, CleanupOrigin, CleanupOutcome, DispatchEvidence, EventPoll, IdentityMode, JarvisBridge},
    jarvis_identity,
    routing::{
        assess_turn, classify_content, plan_route_for_turn, ContentPolicy, HealthClass, ProviderClass, ProviderInfo,
        RoutePlan,
    },
    runtime::{Admission, ProviderRuntime},
    types::{ChatRequest, ChatResponse, Message},
    usage::{LimitError, UsageTracker},
    voice_routing::{CloudTurn, Reservation, VoiceRouter},
};

const ROUTE: &str = "/v1/chat/completions";
const JARVIS_QUICK_TIMEOUT: Duration = Duration::from_secs(4);
const JARVIS_EVENT_TIMEOUT: Duration = Duration::from_secs(60);

#[cfg(test)]
type GatewayTestHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
static STATUS_REPLY_HOOK: std::sync::Mutex<Option<GatewayTestHook>> = std::sync::Mutex::new(None);

#[cfg(test)]
static CANCEL_REPORT_HOOK: std::sync::Mutex<Option<GatewayTestHook>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn run_status_reply_hook() {
    let hook = STATUS_REPLY_HOOK
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().cloned());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn run_cancel_report_hook() {
    let hook = CANCEL_REPORT_HOOK
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().cloned());
    if let Some(hook) = hook {
        hook();
    }
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub providers: Vec<Arc<ProviderRuntime>>,
    pub audit: AuditLogger,
    pub usage: Arc<UsageTracker>,
    pub approvals: Arc<ApprovalBroker>,
    pub jarvis: JarvisBridge,
    pub voice: VoiceRouter,
    pub started_at: Instant,
    /// Set on the clone serving the local-only chat route.
    local_only: bool,
    pub last_route: Arc<Mutex<Option<Value>>>,
}

pub fn build_router(config: Config) -> Result<Router, ConfigError> {
    let jarvis = JarvisBridge::from_config(&config.jarvis);
    build_router_with_jarvis(config, jarvis)
}

pub fn build_router_with_jarvis(
    config: Config,
    jarvis: JarvisBridge,
) -> Result<Router, ConfigError> {
    config.validate()?;
    let failure_threshold = config.failure_threshold;
    let cooldown = config.provider_cooldown;
    let slow_threshold = config.slow_threshold;
    let providers = config
        .providers
        .iter()
        .map(|spec| {
            let provider = spec.build()?;
            Ok(Arc::new(ProviderRuntime::new(
                provider,
                failure_threshold,
                cooldown,
                slow_threshold,
            )))
        })
        .collect::<Result<Vec<_>, ConfigError>>()?;
    let audit = AuditLogger::new(config.audit_log.as_deref())?;
    let usage = Arc::new(UsageTracker::new(
        config.usage_file.clone(),
        config.daily_token_limit,
        config.daily_request_limit,
    ));
    let approvals = Arc::new(ApprovalBroker::new(config.approval_ttl));
    let max_request_bytes = config.max_request_bytes;
    let state = AppState {
        config: Arc::new(config.clone()),
        providers,
        audit,
        usage,
        approvals,
        jarvis,
        voice: {
            let voice = VoiceRouter::default();
            if config.voice_routing.consent_at_start {
                voice.select(None, Some(true));
            }
            voice
        },
        local_only: false,
        started_at: Instant::now(),
        last_route: Arc::new(Mutex::new(None)),
    };

    Ok(Router::new()
        .route("/health", get(health))
        .route("/v1/models", get(models))
        .route("/v1/capabilities", get(capabilities))
        .route("/v1/diagnostics", get(diagnostics))
        .route("/v1/status", get(status))
        .route("/v1/voice/session", post(voice_session))
        .route("/v1/approvals", post(create_approval))
        .route("/v1/approvals/{id}", get(get_approval))
        .route("/v1/approvals/{id}/decision", post(decide_approval))
        .route("/v1/approvals/{id}/wait", post(wait_approval))
        // Same pipeline, but no cloud candidate can ever be selected. A gateway
        // without this route answers 404 before anything is sent anywhere.
        .route("/v1/local/chat/completions", post(local_chat_completions))
        .route("/v1/jarvis/status", get(jarvis_status))
        .route("/v1/jarvis/capabilities", get(jarvis_capabilities))
        .route("/v1/jarvis/diagnostics", get(jarvis_diagnostics))
        .route("/v1/jarvis/telemetry", get(jarvis_telemetry))
        .route("/v1/jarvis/mode", post(jarvis_mode))
        .route("/v1/jarvis/model", post(jarvis_model))
        .route("/v1/jarvis/cancel", post(jarvis_cancel))
        .route("/v1/jarvis/ask", post(jarvis_ask))
        .route(ROUTE, post(chat_completions))
        .fallback(not_found)
        .with_state(state.clone())
        .layer(DefaultBodyLimit::max(max_request_bytes))
        .layer(middleware::from_fn_with_state(state.clone(), auth_middleware))
        .layer(middleware::from_fn_with_state(state, cors_middleware)))
}

async fn cors_middleware(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    let allowed = origin == Some(state.config.allowed_origin.as_str());
    let preflight = request.method() == Method::OPTIONS
        && request
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);

    if preflight {
        if !allowed {
            return StatusCode::FORBIDDEN.into_response();
        }
        let mut response = StatusCode::NO_CONTENT.into_response();
        let headers = response.headers_mut();
        if let Ok(value) = HeaderValue::from_str(&state.config.allowed_origin) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        }
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("authorization, content-type"),
        );
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
        headers.insert(
            header::VARY,
            HeaderValue::from_static(
                "Origin, Access-Control-Request-Method, Access-Control-Request-Headers",
            ),
        );
        return response;
    }

    let mut response = next.run(request).await;
    if allowed {
        if let Ok(value) = HeaderValue::from_str(&state.config.allowed_origin) {
            response
                .headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        }
        response.headers_mut().insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static(
                "x-ferrum-provider, x-ferrum-provider-class, x-ferrum-model, x-ferrum-routing-mode, x-ferrum-routing-reason",
            ),
        );
        response
            .headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    response
}

async fn auth_middleware(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let presented = auth::bearer_token(request.headers());
    match presented {
        Some(token) if auth::token_matches(token, &state.config.token) => {
            next.run(request).await
        }
        _ => error_json(
            StatusCode::UNAUTHORIZED,
            "invalid_api_key",
            "Missing or invalid bearer token",
            "authentication_error",
        ),
    }
}

async fn health(State(state): State<AppState>) -> Response {
    Json(json!({
        "status": "ok",
        "service": "ferrum-gateway",
        "bind": "127.0.0.1",
        "gatewayInstanceId": state.jarvis.gateway_instance_id(),
        "identityMode": state.jarvis.identity_mode().as_str()
    }))
    .into_response()
}

async fn models(State(state): State<AppState>) -> Response {
    let default_model = state.config.default_model();
    let created = now_secs();
    let mut groups: Vec<(String, Vec<&Arc<ProviderRuntime>>)> = Vec::new();
    for runtime in &state.providers {
        let model = runtime.provider().model().to_string();
        if let Some((_, runtimes)) = groups.iter_mut().find(|(name, _)| *name == model) {
            runtimes.push(runtime);
        } else {
            groups.push((model, vec![runtime]));
        }
    }
    let mut data = Vec::new();
    for (model, runtimes) in groups {
        let mut snapshots = Vec::new();
        for runtime in &runtimes {
            snapshots.push(runtime.snapshot().await);
        }
        let key_present = runtimes
            .iter()
            .any(|runtime| runtime.provider().key_present());
        let key_required = runtimes
            .iter()
            .all(|runtime| runtime.provider().requires_key());
        let available = runtimes.iter().any(|runtime| runtime.configured());
        let health = if snapshots.iter().any(|item| item.status == "healthy") {
            "healthy"
        } else if snapshots.iter().any(|item| item.status == "slow") {
            "slow"
        } else {
            "failed"
        };
        let last_error_at = snapshots
            .iter()
            .filter_map(|item| item.last_error_at.clone())
            .max();
        let classes: Vec<ProviderClass> = runtimes
            .iter()
            .filter_map(|runtime| {
                state
                    .config
                    .providers
                    .iter()
                    .find(|spec| spec.name() == runtime.provider().name())
                    .map(ProviderClass::from)
            })
            .collect();
        let provider_class = if !classes.is_empty()
            && classes.iter().all(|class| *class == ProviderClass::Local)
        {
            "local"
        } else if !classes.is_empty()
            && classes.iter().all(|class| *class == ProviderClass::Cloud)
        {
            "cloud"
        } else {
            "mixed"
        };
        data.push(json!({
            "id": model,
            "object": "model",
            "created": created,
            "owned_by": runtimes[0].provider().name(),
            "provider": runtimes[0].provider().name(),
            "provider_class": provider_class,
            "key_required": key_required,
            "key_present": key_present,
            "available": available,
            "default": model == default_model,
            "health": health,
            "last_error_at": last_error_at,
            "half_open": snapshots.iter().any(|item| item.half_open),
        }));
    }
    Json(json!({
        "object": "list",
        "data": data,
        "routing": {
            "mode": state.config.routing.mode.as_str(),
            "cloud_opt_in": state.config.routing.cloud_opt_in
        }
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct ApprovalRequest {
    action: String,
    #[serde(default)]
    detail: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApprovalDecisionRequest {
    approved: bool,
}

async fn create_approval(
    State(state): State<AppState>,
    Json(body): Json<ApprovalRequest>,
) -> Response {
    if body.action.trim().is_empty() {
        return error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "action must not be empty",
            "invalid_request_error",
        );
    }
    let view = state
        .approvals
        .create(body.action.trim().to_string(), body.detail);
    (StatusCode::CREATED, Json(view)).into_response()
}

async fn get_approval(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.approvals.get(&id) {
        Ok(view) => Json(view).into_response(),
        Err(ApprovalError::NotFound(_)) => approval_not_found(),
        Err(ApprovalError::AlreadyDecided(view)) => Json(view).into_response(),
    }
}

async fn decide_approval(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<ApprovalDecisionRequest>,
) -> Response {
    match state.approvals.decide(&id, body.approved) {
        Ok(view) => Json(view).into_response(),
        Err(ApprovalError::NotFound(_)) => approval_not_found(),
        Err(ApprovalError::AlreadyDecided(view)) => approval_conflict(&view),
    }
}

async fn wait_approval(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.approvals.wait(&id).await {
        Ok(view) => Json(view).into_response(),
        Err(ApprovalError::NotFound(_)) => approval_not_found(),
        Err(ApprovalError::AlreadyDecided(view)) => approval_conflict(&view),
    }
}

fn approval_not_found() -> Response {
    error_json(
        StatusCode::NOT_FOUND,
        "approval_not_found",
        "Approval request not found",
        "invalid_request_error",
    )
}

fn approval_conflict(view: &ApprovalView) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": {
                "message": "Approval request was already decided",
                "type": "invalid_request_error",
                "code": "approval_already_decided"
            },
            "approval": view
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------- contract v1

async fn capabilities(State(state): State<AppState>) -> Response {
    let id = contract::request_id(None);
    let jarvis = state.jarvis.status_snapshot();
    let components = vec![
        json!({
            "component": "evolution-gateway",
            "connection": "connected",
            "configured": true,
            "protocol": contract::PROTO,
            "fields": {
                "contract": contract::CONTRACT_VERSION,
                "release": env!("CARGO_PKG_VERSION")
            }
        }),
        json!({
            "component": "ferrum-jarvis",
            "connection": if jarvis.configured && jarvis.connected { "connected" } else { "disconnected" },
            "configured": jarvis.configured,
            "protocol": "e01b-stdio/1",
            "detail": jarvis.last_error
        }),
        json!({
            "component": "system-bridge",
            "connection": "disconnected",
            "configured": false,
            "detail": "E01-B: Live-Telemetrie und Systemereignisse folgen mit Codex."
        }),
        json!({
            "component": "j04-wallpaper",
            "connection": "disconnected",
            "configured": false,
            "detail": "J04SIG2 v2 bleibt unverändert; keine Steuerung aus der UI."
        })
    ];
    let data = json!({
        "component": "evolution-gateway",
        "contract": contract::PROTO,
        "release": contract::CONTRACT_VERSION,
        "capabilities": [
            "chat.completions", "chat.streaming", "models.list", "approvals",
            "usage", "audit", "contract.v1", "diagnostics", "capabilities",
            "jarvis.adapter", jarvis_identity::CAPABILITY_IDENTITY_V1,
            jarvis_identity::CAPABILITY_PROBE_NOSPAWN
        ],
        "gatewayInstanceId": state.jarvis.gateway_instance_id(),
        "identityMode": state.jarvis.identity_mode().as_str(),
        "asksStarted": state.jarvis.asks_started(),
        "components": components
    });
    Json(contract::envelope("capabilities", &id, data)).into_response()
}

async fn diagnostics(State(state): State<AppState>) -> Response {
    let id = contract::request_id(None);
    let jarvis = state.jarvis.status_snapshot();
    let jarvis_routing = if jarvis.configured {
        state
            .jarvis
            .request_with_identity_async(json!({"op": "diagnostics"}), Duration::from_millis(1500))
            .await
            .ok()
    } else {
        None
    };
    let reply_jid = jarvis_routing
        .as_ref()
        .and_then(|reply| reply.jarvis_instance_id.clone());
    let mut models: Vec<String> = Vec::new();
    for runtime in &state.providers {
        let model = runtime.provider().model().to_string();
        if !models.contains(&model) {
            models.push(model);
        }
    }
    let mut jarvis_diag = json!({
        "configured": jarvis.configured,
        "connected": jarvis.connected || jarvis_routing.is_some(),
        "lastError": jarvis.last_error,
        "protocol": "e01b-stdio/1",
        "gatewayInstanceId": state.jarvis.gateway_instance_id(),
        "jarvisInstanceId": reply_jid,
        "asksStarted": state.jarvis.asks_started(),
        "identityMode": state.jarvis.identity_mode().as_str(),
        "cleanup": state.jarvis.cleanup_status()
    });
    if let Some(reply) = jarvis_routing {
        jarvis_diag["adaptive"] = reply.data;
    }
    let data = json!({
        "component": "evolution-gateway",
        "contract": contract::PROTO,
        "release": contract::CONTRACT_VERSION,
        "gatewayInstanceId": state.jarvis.gateway_instance_id(),
        "jarvisInstanceId": reply_jid,
        "asksStarted": state.jarvis.asks_started(),
        "identityMode": state.jarvis.identity_mode().as_str(),
        "uptimeMs": state.started_at.elapsed().as_millis() as u64,
        "gateway": {
            "bind": state.config.bind,
            "port": state.config.port,
            "providerCount": state.providers.len(),
            "models": models,
            "defaultModel": state.config.default_model(),
            "mockOnly": state.config.has_mock_provider()
        },
        "jarvis": jarvis_diag,
        "telemetry": {
            "liveSource": false,
            "demoSource": true,
            "systemBridge": "disconnected"
        }
    });
    Json(contract::envelope("diagnostics", &id, data)).into_response()
}

async fn jarvis_diagnostics(State(state): State<AppState>) -> Response {
    let id = contract::request_id(None);
    if !state.jarvis.is_configured() {
        let error = BridgeError::Unavailable(state.jarvis.disabled_reason());
        return jarvis_error_response(&id, &error);
    }
    match state
        .jarvis
        .request_with_identity_async(json!({"op": "diagnostics"}), JARVIS_QUICK_TIMEOUT)
        .await
    {
        Ok(reply) => {
            let mut data = reply.data;
            data["component"] = json!("ferrum-jarvis");
            data["contract"] = json!(contract::PROTO);
            data["gatewayInstanceId"] = json!(state.jarvis.gateway_instance_id());
            data["jarvisInstanceId"] = json!(reply.jarvis_instance_id);
            data["identityMode"] = json!(state.jarvis.identity_mode().as_str());
            data["asksStarted"] = json!(state.jarvis.asks_started());
            Json(contract::envelope("diagnostics", &id, data)).into_response()
        }
        Err(error) => jarvis_error_response(&id, &error),
    }
}

fn jarvis_status_data(data: &Value) -> Value {
    let connected = data
        .get("connected")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mode = data.get("mode").and_then(Value::as_str).unwrap_or("–");
    let state_label = data
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    json!({
        "component": "ferrum-jarvis",
        "connection": if connected { "connected" } else { "disconnected" },
        "configured": true,
        "protocol": data
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("e01b-stdio/1"),
        "detail": format!("Modus {mode} · Zustand {state_label}"),
        "fields": data
    })
}

fn jarvis_error_response(id: &str, error: &BridgeError) -> Response {
    let code = error.contract_code();
    let status = StatusCode::from_u16(contract::http_status(code))
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let mut data = contract::error_data(code, error.message());
    if let Some(detail) = error.detail() {
        data["detail"] = json!(detail);
    }
    (
        status,
        Json(contract::envelope("error", id, data)),
    )
        .into_response()
}

fn identity_error_response(
    id: &str,
    state: &AppState,
    code: &str,
    message: String,
    outcome: Option<CleanupOutcome>,
) -> Response {
    identity_error_response_with_child(
        id,
        state,
        code,
        message,
        outcome,
        state.jarvis.current_jarvis_instance_id(),
    )
}

fn identity_error_response_with_child(
    id: &str,
    state: &AppState,
    code: &str,
    message: String,
    outcome: Option<CleanupOutcome>,
    jarvis_instance_id: Option<String>,
) -> Response {
    let status = StatusCode::from_u16(contract::http_status(code)).unwrap_or(StatusCode::BAD_REQUEST);
    let mut data = contract::error_data(code, message);
    data["gatewayInstanceId"] = json!(state.jarvis.gateway_instance_id());
    data["jarvisInstanceId"] = json!(jarvis_instance_id);
    data["identityMode"] = json!(state.jarvis.identity_mode().as_str());
    if let Some(outcome) = outcome {
        data["cleanup"] = json!({
            "outcome": outcome.as_str(),
            "unconfirmed": outcome.is_unconfirmed()
        });
    }
    (status, Json(contract::envelope("error", id, data))).into_response()
}

fn attach_status_identity(
    state: &AppState,
    mut data: Value,
    jarvis_instance_id: Option<String>,
) -> Value {
    data["gatewayInstanceId"] = json!(state.jarvis.gateway_instance_id());
    data["jarvisInstanceId"] = json!(jarvis_instance_id);
    data["asksStarted"] = json!(state.jarvis.asks_started());
    data["identityMode"] = json!(state.jarvis.identity_mode().as_str());
    data["cleanup"] = state.jarvis.cleanup_status();
    // A running cloud turn is an active turn: callers confirm the end of a
    // cancelled turn through `active`.
    if let Some(turn) = state.voice.active_turn() {
        data["active"] = json!(turn);
        if !data["fields"].is_object() {
            data["fields"] = json!({});
        }
        data["fields"]["active"] = json!(turn);
    }
    if voice_cloud_configured(state) {
        data["voiceRouting"] = json!({
            "mode": state.config.routing.mode.as_str(),
            "userForcedLocal": state.voice.user_forced_local(),
        });
    }
    data
}

fn status_error_connection(error: &BridgeError) -> &'static str {
    match error {
        BridgeError::Timeout | BridgeError::Uncertain { .. } => "uncertain",
        BridgeError::Unavailable(_)
        | BridgeError::NotSent { .. }
        | BridgeError::IdSpaceExhausted
        | BridgeError::Protocol(_)
        | BridgeError::Remote { .. } => "unavailable",
    }
}

#[derive(Debug, Default, Deserialize)]
struct StatusQuery {
    #[serde(default)]
    probe: Option<String>,
}

fn probe_requested(query: &StatusQuery) -> bool {
    matches!(
        query.probe.as_deref().map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("1") | Some("true") | Some("yes") | Some("on")
    )
}

async fn jarvis_status(
    State(state): State<AppState>,
    Query(query): Query<StatusQuery>,
) -> Response {
    let id = contract::request_id(None);
    if !state.jarvis.is_configured() {
        let data = attach_status_identity(
            &state,
            json!({
                "component": "ferrum-jarvis",
                "connection": "disconnected",
                "configured": false,
                "protocol": "e01b-stdio/1",
                "jarvisInstanceId": null,
                "detail": state.jarvis.disabled_reason()
            }),
            None,
        );
        return Json(contract::envelope("component.status", &id, data)).into_response();
    }
    if probe_requested(&query) {
        // No-spawn probe: never create a child. If no child is connected,
        // answer idle directly; otherwise ask only the existing child.
        if state.jarvis.current_jarvis_instance_id().is_none() {
            let data = attach_status_identity(
                &state,
                json!({
                    "component": "ferrum-jarvis",
                    "connection": "idle",
                    "configured": true,
                    "protocol": "e01b-stdio/1",
                    "jarvisInstanceId": null,
                    "active": null
                }),
                None,
            );
            return Json(contract::envelope("component.status", &id, data)).into_response();
        }
        return match state
            .jarvis
            .request_no_spawn_with_identity_async(json!({"op": "status"}), JARVIS_QUICK_TIMEOUT)
            .await
        {
            Ok(reply) => {
                #[cfg(test)]
                run_status_reply_hook();
                let mut data = jarvis_status_data(&reply.data);
                data["active"] = reply.data.get("active").cloned().unwrap_or(Value::Null);
                let data = attach_status_identity(&state, data, reply.jarvis_instance_id);
                Json(contract::envelope("component.status", &id, data)).into_response()
            }
            Err(error) => {
                let connection = status_error_connection(&error);
                let data = attach_status_identity(
                    &state,
                    json!({
                        "component": "ferrum-jarvis",
                        "connection": connection,
                        "configured": true,
                        "protocol": "e01b-stdio/1",
                        "jarvisInstanceId": null,
                        "active": null,
                        "detail": error.message()
                    }),
                    None,
                );
                Json(contract::envelope("component.status", &id, data)).into_response()
            }
        };
    }
    match state
        .jarvis
        .request_with_identity_async(json!({"op": "status"}), JARVIS_QUICK_TIMEOUT)
        .await
    {
        Ok(reply) => {
            let data = attach_status_identity(
                &state,
                jarvis_status_data(&reply.data),
                reply.jarvis_instance_id,
            );
            Json(contract::envelope("component.status", &id, data)).into_response()
        }
        Err(error) => {
            let data = attach_status_identity(
                &state,
                json!({
                    "component": "ferrum-jarvis",
                    "connection": "disconnected",
                    "configured": true,
                    "protocol": "e01b-stdio/1",
                    "detail": error.message()
                }),
                None,
            );
            Json(contract::envelope("component.status", &id, data)).into_response()
        }
    }
}

async fn jarvis_capabilities(State(state): State<AppState>) -> Response {
    let id = contract::request_id(None);
    if !state.jarvis.is_configured() {
        let error = BridgeError::Unavailable(state.jarvis.disabled_reason());
        return jarvis_error_response(&id, &error);
    }
    match state
        .jarvis
        .request_with_identity_async(json!({"op": "capabilities"}), JARVIS_QUICK_TIMEOUT)
        .await
    {
        Ok(reply) => {
            let data = reply.data;
            let mut capabilities = vec![
                "jarvis.awareness".to_string(),
                "jarvis.modes".to_string(),
                "jarvis.telemetry".to_string(),
                jarvis_identity::CAPABILITY_IDENTITY_V1.to_string(),
                jarvis_identity::CAPABILITY_PROBE_NOSPAWN.to_string(),
            ];
            if data.get("stream").and_then(Value::as_bool).unwrap_or(false) {
                capabilities.push("jarvis.stream".to_string());
            }
            if data.get("cancel").and_then(Value::as_bool).unwrap_or(false) {
                capabilities.push("jarvis.cancel".to_string());
            }
            let mut payload = data;
            payload["component"] = json!("ferrum-jarvis");
            payload["contract"] = json!(contract::PROTO);
            payload["capabilities"] = json!(capabilities);
            payload["gatewayInstanceId"] = json!(state.jarvis.gateway_instance_id());
            payload["jarvisInstanceId"] = json!(reply.jarvis_instance_id);
            payload["identityMode"] = json!(state.jarvis.identity_mode().as_str());
            payload["asksStarted"] = json!(state.jarvis.asks_started());
            Json(contract::envelope("capabilities", &id, payload)).into_response()
        }
        Err(error) => jarvis_error_response(&id, &error),
    }
}

async fn jarvis_telemetry(State(state): State<AppState>) -> Response {
    let id = contract::request_id(None);
    if !state.jarvis.is_configured() {
        let error = BridgeError::Unavailable(state.jarvis.disabled_reason());
        return jarvis_error_response(&id, &error);
    }
    match state
        .jarvis
        .request_async(json!({"op": "telemetry"}), JARVIS_QUICK_TIMEOUT)
        .await
    {
        Ok(data) => {
            let payload = build_jarvis_telemetry(&data);
            Json(contract::envelope("telemetry.snapshot", &id, payload)).into_response()
        }
        Err(error) => jarvis_error_response(&id, &error),
    }
}

/// E01-B telemetry keys, their canonical contract field and conversion.
const JARVIS_TELEMETRY_MAP: &[(&str, &str, &str)] = &[
    ("cpu", "cpuLoadPct", "raw"),
    ("gpu", "gpuLoadPct", "raw"),
    ("cpuTemp", "cpuTempC", "raw"),
    ("gpuTemp", "gpuTempC", "raw"),
    ("vram", "vramUsedGb", "gib"),
    ("vramTotal", "vramTotalGb", "gib"),
    ("ram", "ramUsedGb", "gib"),
    ("ramTotal", "ramTotalGb", "gib"),
    ("gpuPower", "gpuPowerW", "raw"),
    ("gpuClock", "gpuClockMhz", "raw"),
];

const JARVIS_TELEMETRY_KEYS: &[&str] = &[
    "cpu", "gpu", "cpuTemp", "gpuTemp", "vram", "vramTotal", "ram", "ramTotal",
    "gpuPower", "gpuClock", "fan1", "fan2", "fan3", "fan4", "nvme", "gaming",
];

/// Converts the E01-B `telemetry` response into a contract telemetry snapshot.
/// Only fresh numeric readings enter `values`; every raw field stays visible in
/// `readings` (fresh/stale/missing/invalid) so the UI can show missing sensors.
fn build_jarvis_telemetry(data: &Value) -> Value {
    let source = data.get("source").cloned().unwrap_or(Value::Null);
    let raw_values = data
        .get("values")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut readings = serde_json::Map::new();
    let mut fresh = 0u64;
    let mut stale = 0u64;
    let mut missing = 0u64;
    let mut invalid = 0u64;

    let mut keys: Vec<String> = JARVIS_TELEMETRY_KEYS
        .iter()
        .map(|key| key.to_string())
        .collect();
    for key in raw_values.keys() {
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }

    for key in &keys {
        let Some(entry) = raw_values.get(key).and_then(Value::as_object) else {
            readings.insert(key.clone(), json!({"state": "missing"}));
            missing += 1;
            continue;
        };
        let state = entry.get("state").and_then(Value::as_str).unwrap_or("invalid");
        let has_number = entry.get("value").and_then(Value::as_f64).is_some();
        let normalized_state = match state {
            "fresh" if has_number => {
                fresh += 1;
                "fresh"
            }
            "fresh" => {
                invalid += 1;
                "invalid"
            }
            "stale" => {
                stale += 1;
                "stale"
            }
            "missing" => {
                missing += 1;
                "missing"
            }
            _ => {
                invalid += 1;
                "invalid"
            }
        };
        let mut copy = entry.clone();
        copy.insert("state".to_string(), json!(normalized_state));
        readings.insert(key.clone(), Value::Object(copy));
    }

    let mut values = serde_json::Map::new();
    for (raw_key, canonical, conversion) in JARVIS_TELEMETRY_MAP {
        if let Some(entry) = readings.get(*raw_key) {
            let is_fresh = entry.get("state").and_then(Value::as_str) == Some("fresh");
            if is_fresh {
                if let Some(number) = entry.get("value").and_then(Value::as_f64) {
                    let converted = if *conversion == "gib" {
                        number / 1_073_741_824.0
                    } else {
                        number
                    };
                    values.insert((*canonical).to_string(), json!(converted));
                }
            }
        }
    }

    let trust_raw = source.get("trust").and_then(Value::as_str).unwrap_or("");
    let signed = trust_raw.eq_ignore_ascii_case("j04sig2");
    let profile = source
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("normal");
    let stale_after = if profile.eq_ignore_ascii_case("eco") {
        12_000
    } else {
        5_000
    };
    let observed_at = source
        .get("checkedMs")
        .and_then(Value::as_u64)
        .unwrap_or_else(contract::now_ms);
    let seq = source.get("seq").and_then(Value::as_u64).unwrap_or(0);

    json!({
        "schema": "ferrum.telemetry.snapshot.v1",
        "source": "ferrum-core",
        "trust": "j04sig2-signed",
        "live": signed && fresh > 0,
        "seq": seq,
        "observedAt": observed_at,
        "staleAfterMs": stale_after,
        "values": Value::Object(values),
        "availability": {
            "fresh": fresh,
            "stale": stale,
            "missing": missing,
            "invalid": invalid,
            "total": keys.len()
        },
        "readings": Value::Object(readings),
        "detail": {
            "source": source,
            "profile": profile
        }
    })
}

#[derive(Debug, Deserialize)]
struct JarvisModeRequest {
    mode: String,
}

async fn jarvis_mode(
    State(state): State<AppState>,
    Json(body): Json<JarvisModeRequest>,
) -> Response {
    let id = contract::request_id(None);
    if !state.jarvis.is_configured() {
        let error = BridgeError::Unavailable(state.jarvis.disabled_reason());
        return jarvis_error_response(&id, &error);
    }
    // LOCAL blocks cloud routing at once, whether or not the child confirms.
    let selected = body.mode.trim().to_ascii_uppercase();
    if selected == "LOCAL" {
        state.voice.set_user_forced_local(true);
    }
    match state
        .jarvis
        .request_async(
            json!({"op": "mode", "mode": body.mode.trim()}),
            JARVIS_QUICK_TIMEOUT,
        )
        .await
    {
        Ok(data) => {
            if selected != "LOCAL" {
                state.voice.set_user_forced_local(false);
            }
            Json(contract::envelope(
                "component.status",
                &id,
                jarvis_status_data(&data),
            ))
            .into_response()
        }
        Err(error) => jarvis_error_response(&id, &error),
    }
}

#[derive(Debug, Deserialize)]
struct JarvisModelRequest {
    model: String,
}

async fn jarvis_model(
    State(state): State<AppState>,
    Json(body): Json<JarvisModelRequest>,
) -> Response {
    let id = contract::request_id(None);
    if !state.jarvis.is_configured() {
        let error = BridgeError::Unavailable(state.jarvis.disabled_reason());
        return jarvis_error_response(&id, &error);
    }
    match state
        .jarvis
        .request_async(
            json!({"op": "model", "model": body.model.trim()}),
            JARVIS_QUICK_TIMEOUT,
        )
        .await
    {
        Ok(data) => Json(contract::envelope(
            "component.status",
            &id,
            jarvis_status_data(&data),
        ))
        .into_response(),
        Err(error) => jarvis_error_response(&id, &error),
    }
}

#[derive(Debug, Deserialize)]
struct JarvisCancelRequest {
    target: u32,
    #[serde(default, rename = "gatewayInstanceId")]
    gateway_instance_id: Option<String>,
    #[serde(default, rename = "jarvisInstanceId")]
    jarvis_instance_id: Option<String>,
}

async fn jarvis_cancel(
    State(state): State<AppState>,
    Json(body): Json<JarvisCancelRequest>,
) -> Response {
    let id = contract::request_id(None);
    if !state.jarvis.is_configured() {
        let error = BridgeError::Unavailable(state.jarvis.disabled_reason());
        return jarvis_error_response(&id, &error);
    }
    let mode = state.jarvis.identity_mode();
    let strict = mode == IdentityMode::Strict;
    let gw_present = body.gateway_instance_id.is_some();
    let jv_present = body.jarvis_instance_id.is_some();
    let valid_ids = body
        .gateway_instance_id
        .as_deref()
        .map(jarvis_identity::is_valid_instance_id)
        .unwrap_or(false)
        && body
            .jarvis_instance_id
            .as_deref()
            .map(jarvis_identity::is_valid_instance_id)
            .unwrap_or(false);
    if strict {
        if !gw_present || !jv_present || !valid_ids {
            return identity_error_response(
                &id,
                &state,
                "identity_required",
                "Strict cancel requires valid gatewayInstanceId and jarvisInstanceId.".to_string(),
                None,
            );
        }
    } else if gw_present != jv_present {
        return error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Legacy cancel accepts either no IDs or both IDs; partial identity is rejected.",
            "invalid_request_error",
        );
    } else if gw_present && !valid_ids {
        return identity_error_response(
            &id,
            &state,
            "identity_required",
            "Cancel identity fields must be 32 lowercase hex digits.".to_string(),
            None,
        );
    }
    if let Some(provided_gw) = body.gateway_instance_id.as_deref() {
        if provided_gw != state.jarvis.gateway_instance_id() {
            return identity_error_response(
                &id,
                &state,
                "identity_mismatch",
                "gatewayInstanceId does not match this gateway process.".to_string(),
                None,
            );
        }
    }
    if !jv_present {
        if let Some(mut done) = state.voice.cancel(body.target) {
            // Closed channel = the upstream stream is dropped.
            let closed = tokio::time::timeout(Duration::from_millis(250), async {
                while done.changed().await.is_ok() {}
            })
            .await
            .is_ok();
            let data = json!({
                "component": "ferrum-jarvis",
                "configured": true,
                "detail": "Cloud turn cancelled; the remote end cannot be verified.",
                "gatewayInstanceId": state.jarvis.gateway_instance_id(),
                "jarvisInstanceId": null,
                "identityMode": mode.as_str(),
                "cleanup": {
                    "outcome": if closed { "cloud_stream_dropped" } else { "ack_timeout" },
                    "unconfirmed": !closed,
                    "remoteEndVerified": false
                }
            });
            return Json(contract::envelope("component.status", &id, data)).into_response();
        }
    }
    let bridge = state.jarvis.clone();
    let target = body.target;
    let gateway_id = if strict || gw_present {
        body.gateway_instance_id.clone()
    } else {
        None
    };
    let jarvis_id = if strict || gw_present {
        body.jarvis_instance_id.clone()
    } else {
        None
    };
    let report = tokio::task::spawn_blocking(move || {
        bridge.cancel_controlled(
            target,
            gateway_id.as_deref(),
            jarvis_id.as_deref(),
            strict,
            Duration::from_millis(250),
        )
    })
    .await;
    let report = match report {
        Ok(Ok(report)) => report,
        Ok(Err(error)) => return jarvis_error_response(&id, &error),
        Err(error) => {
            let error = BridgeError::Uncertain {
                code: "bridge_unavailable".to_string(),
                message: format!("JARVIS-Task fehlgeschlagen: {error}"),
            };
            return jarvis_error_response(&id, &error);
        }
    };
    #[cfg(test)]
    run_cancel_report_hook();
    match report.outcome {
        CleanupOutcome::Written
        | CleanupOutcome::DedupSkipped
        | CleanupOutcome::AckTimeout
        | CleanupOutcome::NotDispatched
        | CleanupOutcome::AlreadyTerminal => {
            let connected = state.jarvis.status_snapshot().connected;
            let data = json!({
                "component": "ferrum-jarvis",
                "connection": if connected { "connected" } else { "disconnected" },
                "configured": true,
                "protocol": "e01b-stdio/1",
                "detail": "Cancel submitted through correlated cleanup path.",
                "fields": {"connected": connected, "active": null},
                "gatewayInstanceId": report.gateway_instance_id,
                "jarvisInstanceId": report.jarvis_instance_id,
                "identityMode": mode.as_str(),
                "cleanup": {
                    "outcome": report.outcome.as_str(),
                    "unconfirmed": report.unconfirmed
                }
            });
            Json(contract::envelope("component.status", &id, data)).into_response()
        }
        CleanupOutcome::SkippedInstanceMismatch | CleanupOutcome::SkippedChildAbsent => {
            identity_error_response_with_child(
                &id,
                &state,
                "identity_mismatch",
                format!(
                    "Cancel was not written to a child ({}).",
                    report.outcome.as_str()
                ),
                Some(report.outcome),
                report.jarvis_instance_id.clone(),
            )
        }
        outcome => {
            let status = StatusCode::SERVICE_UNAVAILABLE;
            let mut data = contract::error_data(
                "jarvis_unavailable",
                format!("Cleanup could not be confirmed: {}", outcome.as_str()),
            );
            data["gatewayInstanceId"] = json!(report.gateway_instance_id);
            data["jarvisInstanceId"] = json!(report.jarvis_instance_id);
            data["cleanup"] = json!({
                "outcome": outcome.as_str(),
                "unconfirmed": report.unconfirmed
            });
            (status, Json(contract::envelope("error", &id, data))).into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
struct JarvisAskRequest {
    text: String,
    #[serde(default)]
    voice:bool,
    #[serde(default)]
    preview:bool,
    #[serde(default)]
    external: bool,
    #[serde(default)]
    stream: Option<bool>,
    #[serde(default, rename = "requestId")]
    request_id: Option<String>,
    /// Same per-request data sharing consent as on `/v1/chat/completions`.
    #[serde(default)]
    allow_cloud_context: bool,
}

fn assistant_done_data(text: &str, done: &Value) -> Value {
    let mut data = serde_json::Map::new();
    data.insert("text".to_string(), json!(text));
    for key in [
        "kind",
        "trusted",
        "source",
        "mode",
        "provider",
        "backend",
        "model",
        "focus",
        "speech",
        "displayText",
        "outputTokens",
        "tokensPerSec",
        "routing",
    ] {
        if let Some(value) = done.get(key) {
            if !value.is_null() {
                if key == "source" && value.is_object() {
                    data.insert("measurement".into(),value.clone());
                    if let Some(name)=value.get("source").and_then(Value::as_str) {
                        data.insert("source".into(),json!(name));
                    }
                } else {
                    data.insert(key.to_string(), value.clone());
                }
            }
        }
    }
    Value::Object(data)
}

struct AskOutcome {
    text: String,
    done: Value,
    turn_ref: Value,
}

struct AskFailure {
    error: BridgeError,
    turn_ref: Option<Value>,
    dispatched: bool,
    evidence: DispatchEvidence,
    uncertain: bool,
}

fn voice_busy_error() -> BridgeError {
    BridgeError::NotSent {
        code: "busy".to_string(),
        message: "Es läuft bereits eine Antwort.".to_string(),
    }
}

fn collect_ask(
    voice: &VoiceRouter,
    bridge: &JarvisBridge,
    text: &str,
    external: bool,
    event_timeout: Duration,
) -> Result<AskOutcome, AskFailure> {
    // `_open` marks the child turn until its stream has been collected.
    let (admitted, _open) = match voice.local_admission(false, || bridge.ask(text, external)) {
        Some((admitted, open)) => (admitted, Some(open)),
        None => (Err(voice_busy_error()), None),
    };
    let mut ask = match admitted {
        Ok(ask) => ask,
        Err(error) => {
            let evidence = error.dispatch_evidence();
            return Err(AskFailure {
                error,
                turn_ref: None,
                dispatched: false,
                evidence,
                uncertain: false,
            });
        }
    };
    let mut accumulated = String::new();
    loop {
        match ask.next_event(event_timeout) {
            Err(error) => {
                let evidence = error.dispatch_evidence();
                let turn_ref = Some(ask.turn_ref_for(None));
                let cleanup_origin = if matches!(error, BridgeError::Timeout) {
                    CleanupOrigin::CollectTimeout
                } else {
                    CleanupOrigin::TransportDisconnect
                };
                let _ = ask.request_cleanup(cleanup_origin);
                return Err(AskFailure {
                    error,
                    turn_ref,
                    dispatched: true,
                    evidence,
                    uncertain: true,
                });
            }
            Ok(None) => {
                let _ = ask.request_cleanup(CleanupOrigin::CollectTimeout);
                return Err(AskFailure {
                    error: BridgeError::Protocol("Stream ohne Terminal-Event".to_string()),
                    turn_ref: Some(ask.turn_ref_for(None)),
                    dispatched: true,
                    evidence: DispatchEvidence::Unknown,
                    uncertain: true,
                });
            }
            Ok(Some(event)) => match event.event.as_str() {
                "delta" => {
                    if let Some(piece) = event.data.get("text").and_then(Value::as_str) {
                        accumulated.push_str(piece);
                    }
                }
                "done" => {
                    return Ok(AskOutcome {
                        text: accumulated,
                        done: event.data,
                        turn_ref: ask.turn_ref_for(event.jarvis_instance_id.as_deref()),
                    })
                }
                "error" => {
                    let code = event
                        .data
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("worker_error")
                        .to_string();
                    let message = event
                        .data
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("JARVIS-Anfrage fehlgeschlagen.")
                        .to_string();
                    let evidence = event.dispatch_evidence;
                    let dispatched = !matches!(evidence, DispatchEvidence::NotSent);
                    let turn_ref = if dispatched {
                        Some(ask.turn_ref_for(event.jarvis_instance_id.as_deref()))
                    } else {
                        None
                    };
                    return Err(AskFailure {
                        error: BridgeError::Remote { code, message },
                        turn_ref,
                        dispatched,
                        evidence,
                        uncertain: event.uncertain,
                    });
                }
                _ => {}
            },
        }
    }
}

fn assistant_error_value(
    stream_id: &str,
    code: &str,
    message: String,
    turn_ref: Option<Value>,
    dispatched: bool,
    evidence: DispatchEvidence,
    uncertain: bool,
    detail: Option<&str>,
) -> Value {
    let mut data = contract::error_data(code, message);
    if let Some(detail) = detail {
        data["detail"] = json!(detail);
    }
    data = jarvis_identity::with_dispatch_attestation(data, turn_ref, dispatched, evidence);
    if uncertain {
        data["uncertain"] = json!(true);
    }
    contract::envelope("assistant.error", stream_id, data)
}

fn ask_failure_response(id: &str, failure: AskFailure) -> Response {
    let code = failure.error.contract_code();
    let status = StatusCode::from_u16(contract::http_status(code))
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let mut data = contract::error_data(code, failure.error.message());
    if let Some(detail) = failure.error.detail() {
        data["detail"] = json!(detail);
    }
    data = jarvis_identity::with_dispatch_attestation(
        data,
        failure.turn_ref,
        failure.dispatched,
        failure.evidence,
    );
    if failure.uncertain {
        data["uncertain"] = json!(true);
    }
    (
        status,
        Json(contract::envelope("error", id, data)),
    )
        .into_response()
}

async fn jarvis_ask(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<JarvisAskRequest>,
) -> Response {
    // Opt-in: clients that verify refusals ask for the admission reference.
    let admission = headers.contains_key("x-ferrum-admission");
    let id = contract::request_id(body.request_id.as_deref());
    let text = body.text.trim().to_string();
    if text.is_empty() || text.len() > jarvis::MAX_ASK_CHARS {
        let message = format!(
            "text muss 1 bis {} UTF-8-Bytes lang sein",
            jarvis::MAX_ASK_CHARS
        );
        let data = jarvis_identity::with_dispatch_attestation(
            contract::error_data("invalid_request", message),
            None,
            false,
            DispatchEvidence::NotSent,
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(contract::envelope("error", &id, data)),
        )
            .into_response();
    }
    // The legacy online path is not part of this build. Refuse the opt-in here, before
    // any brain or voice request is made.
    if body.external {
        let data = jarvis_identity::with_dispatch_attestation(
            contract::error_data("invalid_request", "external ist in diesem Build nicht vorhanden"),
            None,
            false,
            DispatchEvidence::NotSent,
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(contract::envelope("error", &id, data)),
        )
            .into_response();
    }
    let external = false;
    let modern = matches!(
        std::env::var("FERRUM_BRAIN_LAB").as_deref(),
        Ok("2" | "3" | "4" | "5")
    );
    if body.voice && (body.external || body.preview || body.stream==Some(false) || text.starts_with('/')){
        return StatusCode::BAD_REQUEST.into_response()
    }
    if body.preview {
        if !modern || body.external {return StatusCode::BAD_REQUEST.into_response()}
        return match state
            .jarvis
            .request_with_identity_async(json!({"op":"preview","text":text}), JARVIS_QUICK_TIMEOUT)
            .await
        {
            Ok(reply) => {
                let data = json!({
                    "fields": reply.data,
                    "connection": "connected",
                    "component": "ferrum-jarvis",
                    "gatewayInstanceId": state.jarvis.gateway_instance_id(),
                    "jarvisInstanceId": reply.jarvis_instance_id,
                    "identityMode": state.jarvis.identity_mode().as_str(),
                    "asksStarted": state.jarvis.asks_started(),
                    "turnKind": "preview",
                    "askTurn": false,
                    "inference": false,
                    "dispatched": false,
                    "dispatchEvidence": "not_sent",
                    "turnRef": null
                });
                Json(contract::envelope("component.status",&id,data)).into_response()
            }
            Err(e) => jarvis_error_response(&id,&e),
        }
    }
    // Local JARVIS has exact phrase intents; bridge everyday phrasing only for
    // local requests. External (FCC) questions are forwarded verbatim.
    let question = if external || modern {
        text.clone()
    } else {
        jarvis::normalize_question(&text)
    };
    if !external && !modern {
        if let Some(reply) = jarvis::smalltalk_answer(&text, &id) {
            let gateway_id = state.jarvis.gateway_instance_id().to_string();
            let identity_mode = state.jarvis.identity_mode().as_str();
            let asks_started = state.jarvis.asks_started();
            let done = json!({
                "text": reply,
                "kind": "deterministic",
                "source": "Ferrum Gateway · Smalltalk",
                "trusted": true,
                "gatewayInstanceId": gateway_id,
                "jarvisInstanceId": null,
                "identityMode": identity_mode,
                "asksStarted": asks_started,
                "turnKind": "deterministic_smalltalk",
                "askTurn": false,
                "inference": false,
                "dispatched": false,
                "dispatchEvidence": "not_sent",
                "turnRef": null
            });
            if body.stream == Some(false) {
                return Json(contract::envelope("assistant.done", &id, done)).into_response();
            }
            let sse_id = id.clone();
            let delta_gateway_id = gateway_id.clone();
            let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(4);
            tokio::spawn(async move {
                let delta = contract::envelope(
                    "assistant.delta",
                    &sse_id,
                    json!({
                        "text": reply,
                        "gatewayInstanceId": delta_gateway_id,
                        "jarvisInstanceId": null,
                        "identityMode": identity_mode,
                        "asksStarted": asks_started,
                        "turnKind": "deterministic_smalltalk",
                        "askTurn": false,
                        "inference": false,
                        "dispatched": false,
                        "dispatchEvidence": "not_sent",
                        "turnRef": null
                    }),
                );
                let _ = tx.send(delta).await;
                let done = contract::envelope("assistant.done", &sse_id, done);
                let _ = tx.send(done).await;
            });
            let sse = async_stream::stream! {
                while let Some(value) = rx.recv().await {
                    yield Ok::<Event, Infallible>(Event::default().data(value.to_string()));
                }
            };
            return Sse::new(sse).into_response();
        }
    }
    if body.stream == Some(false) {
        let bridge = state.jarvis.clone();
        let voice = state.voice.clone();
        let question = question.clone();
        let result = tokio::task::spawn_blocking(move || {
            collect_ask(&voice, &bridge, &question, external, JARVIS_EVENT_TIMEOUT)
        })
            .await
            .unwrap_or_else(|error| {
                Err(AskFailure {
                    error: BridgeError::Uncertain {
                        code: "bridge_unavailable".to_string(),
                        message: format!("JARVIS-Task fehlgeschlagen: {error}"),
                    },
                    turn_ref: None,
                    dispatched: true,
                    evidence: DispatchEvidence::Unknown,
                    uncertain: true,
                })
            });
        return match result {
            Ok(outcome) => {
                let mut data = assistant_done_data(&outcome.text, &outcome.done);
                data["turnRef"] = outcome.turn_ref;
                Json(contract::envelope("assistant.done", &id, data)).into_response()
            }
            Err(failure) => ask_failure_response(&id, failure),
        };
    }

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(64);
    let stream_id = id.clone();
    let voice_flag = body.voice && modern;
    let consent = body.allow_cloud_context;
    match decide_voice_route(&state, &question, external, modern, consent).await {
        VoiceRoute::Cloud(cloud) => {
            tokio::spawn(run_cloud_turn(state.clone(), cloud, question, voice_flag, tx, stream_id));
        }
        VoiceRoute::Busy => {
            let error = voice_busy_error();
            let envelope = assistant_error_value(
                &stream_id,
                error.contract_code(),
                error.message(),
                None,
                false,
                error.dispatch_evidence(),
                false,
                error.detail(),
            );
            let _ = tx.try_send(envelope);
        }
        VoiceRoute::Refused(route) => {
            let mut envelope = assistant_error_value(
                &stream_id,
                // A code existing clients already read as "nothing was started".
                "mode_blocked",
                reason_text(route["reason"].as_str().unwrap_or_default()).to_string(),
                None,
                false,
                DispatchEvidence::NotSent,
                false,
                None,
            );
            envelope["data"]["gatewayRouting"] = route;
            let _ = tx.try_send(envelope);
        }
        VoiceRoute::Local(route) => {
            let bridge = state.jarvis.clone();
            let voice = state.voice.clone();
            tokio::task::spawn_blocking(move || {
                // A plain follow-up does not end the cloud conversation.
                let follow_up = route
                    .as_ref()
                    .is_some_and(|route| route["reason"] == "hybrid_followup_local");
                let (admitted, _open) = match voice.local_admission(follow_up, || {
                    bridge.ask_channel(&question, external, voice_flag)
                })
                {
                    Some((admitted, open)) => (admitted, Some(open)),
                    None => (Err(voice_busy_error()), None),
                };
                match admitted {
                    Ok(ask) => relay_child(ask, tx, stream_id, route, admission),
                    Err(error) => {
                        let envelope = assistant_error_value(
                            &stream_id,
                            error.contract_code(),
                            error.message(),
                            None,
                            false,
                            error.dispatch_evidence(),
                            false,
                            error.detail(),
                        );
                        let _ = tx.blocking_send(envelope);
                    }
                }
            });
        }
    }

    let sse = async_stream::stream! {
        while let Some(value) = rx.recv().await {
            yield Ok::<Event, Infallible>(Event::default().data(value.to_string()));
        }
    };
    Sse::new(sse).into_response()
}

/// Relays one child turn into the SSE channel (blocking).
fn relay_child(
    mut ask: jarvis::AskStream,
    tx: tokio::sync::mpsc::Sender<Value>,
    stream_id: String,
    gateway_route: Option<Value>,
    admission: bool,
) {
    let emit = |value: Value| tx.blocking_send(value).is_ok();
    let mut accumulated = String::new();
    let mut speaking_sent = false;
    let mut announced = !admission;
    loop {
        // Poll in short slices so a closed SSE stream cancels JARVIS promptly.
        if tx.is_closed() {
            let _ = ask.request_cleanup(CleanupOrigin::SseDisconnect);
            return;
        }
        let polled = ask.poll_event(Duration::from_millis(100));
        // Reference of the pending request, sent before any outcome: a client compares a
        // refusal against this, not against identity fields of the refusal itself.
        // Deliberately without a `turn` field: admission is not a start.
        if !announced && ask.bound_jarvis_instance_id().is_some() {
            announced = true;
            let data = json!({"state":"thinking","phase":"ACCEPTED","admission":ask.turn_ref_for(None)});
            if !emit(contract::envelope("assistant.state", &stream_id, data)) {
                let _ = ask.request_cleanup(CleanupOrigin::EmitFailure);
                return;
            }
        }
        let event_result = match polled {
            Ok(EventPoll::Idle) => continue,
            Ok(EventPoll::Closed) => Ok(None),
            Ok(EventPoll::Event(event)) => Ok(Some(event)),
            Err(error) => Err(error),
        };
        match event_result {
            Ok(Some(event)) => match event.event.as_str() {
                "start" => {
                    let detail = event
                        .data
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("jarvis");
                    let turn_ref = ask.turn_ref_for(event.jarvis_instance_id.as_deref());
                    let mut meta = json!({"state":"thinking","phase":"THINKING","detail":detail,"turn":ask.id(),"turnRef":turn_ref});
                    for key in ["provider", "backend", "model", "warm", "historyPairs", "routing"] {
                        if !event.data[key].is_null() { meta[key] = event.data[key].clone(); }
                    }
                    if let Some(route) = gateway_route.as_ref() {
                        meta["gatewayRouting"] = route.clone();
                    }
                    let ok = emit(contract::envelope("assistant.state", &stream_id, meta));
                    if !ok {
                        let _ = ask.request_cleanup(CleanupOrigin::EmitFailure);
                        return;
                    }
                }
                "delta" => {
                    let piece = event
                        .data
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if piece.is_empty() {
                        continue;
                    }
                    let turn_ref = ask.turn_ref_for(event.jarvis_instance_id.as_deref());
                    if !speaking_sent {
                        speaking_sent = true;
                        let ok = emit(contract::envelope(
                            "assistant.state",
                            &stream_id,
                            json!({"state":"speaking","phase":"RESPONDING","turn":ask.id(),"turnRef":turn_ref.clone()}),
                        ));
                        if !ok {
                            let _ = ask.request_cleanup(CleanupOrigin::EmitFailure);
                            return;
                        }
                    }
                    accumulated.push_str(piece);
                    let ok = emit(contract::envelope(
                        "assistant.delta",
                        &stream_id,
                        json!({"text": piece, "turnRef": turn_ref}),
                    ));
                    if !ok {
                        let _ = ask.request_cleanup(CleanupOrigin::EmitFailure);
                        return;
                    }
                }
                "done" => {
                    let mut data = assistant_done_data(&accumulated, &event.data);
                    data["turnRef"] = ask.turn_ref_for(event.jarvis_instance_id.as_deref());
                    if let Some(route) = gateway_route.as_ref() {
                        data["gatewayRouting"] = route.clone();
                    }
                    let ok = emit(contract::envelope("assistant.done", &stream_id, data));
                    if !ok {
                        let _ = ask.request_cleanup(CleanupOrigin::EmitFailure);
                    }
                    return;
                }
                "error" => {
                    let code = event
                        .data
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("worker_error");
                    let message = event
                        .data
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("JARVIS-Anfrage fehlgeschlagen.")
                        .to_string();
                    let evidence = event.dispatch_evidence;
                    let dispatched = !matches!(evidence, DispatchEvidence::NotSent);
                    let turn_ref = if dispatched {
                        Some(ask.turn_ref_for(event.jarvis_instance_id.as_deref()))
                    } else {
                        None
                    };
                    let envelope = assistant_error_value(
                        &stream_id,
                        contract::map_jarvis_code(code),
                        message,
                        turn_ref,
                        dispatched,
                        evidence,
                        event.uncertain,
                        None,
                    );
                    let _ = emit(envelope);
                    return;
                }
                _ => {}
            },
            Ok(None) => {
                let envelope = assistant_error_value(
                    &stream_id,
                    "jarvis_error",
                    "JARVIS-Stream endete ohne Abschluss.".to_string(),
                    Some(ask.turn_ref_for(None)),
                    true,
                    DispatchEvidence::Unknown,
                    true,
                    None,
                );
                let _ = emit(envelope);
                return;
            }
            Err(error) => {
                let origin = if matches!(error, BridgeError::Timeout) {
                    CleanupOrigin::StreamTimeout
                } else {
                    CleanupOrigin::TransportDisconnect
                };
                let _ = ask.request_cleanup(origin);
                let evidence = error.dispatch_evidence();
                let envelope = assistant_error_value(
                    &stream_id,
                    error.contract_code(),
                    error.message(),
                    Some(ask.turn_ref_for(None)),
                    true,
                    evidence,
                    true,
                    error.detail(),
                );
                let _ = emit(envelope);
                return;
            }
        }
    }
}

// ----------------------------------------- voice path: cloud route (one policy)

const VOICE_ROUTE: &str = "/v1/jarvis/ask";
/// Sent to cloud providers only; contains no user or system data.
const VOICE_SYSTEM_PROMPT: &str =
    "Du bist VORTEK, ein Sprachassistent. Antworte auf Deutsch, knapp und gut vorlesbar.";

struct CloudRoute {
    reservation: Reservation,
    plan: RoutePlan,
    messages: Vec<Message>,
    conversation: u64,
}

enum VoiceRoute {
    /// Unchanged child path; the value explains why, `None` while cloud
    /// routing is not configured at all.
    Local(Option<Value>),
    Cloud(Box<CloudRoute>),
    Busy,
    /// CLOUD mode: the question needs a model but is not cleared for release.
    Refused(Value),
}

/// The mode the next voice turn is planned in.
fn voice_mode(state: &AppState) -> RoutingMode {
    if state.voice.user_forced_local() {
        return RoutingMode::Local;
    }
    state
        .voice
        .session()
        .0
        .or(state.config.voice_routing.start_mode)
        .unwrap_or(state.config.routing.mode)
}

fn voice_session_view(state: &AppState) -> Value {
    let consent = match state.voice.session().1 {
        Some(true) => "granted",
        Some(false) => "revoked",
        None => "per_request",
    };
    json!({
        "cloud_opt_in": voice_cloud_configured(state),
        "mode": voice_mode(state).as_str(),
        "cloud_consent": consent,
        "user_forced_local": state.voice.user_forced_local(),
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VoiceSessionRequest {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    cloud_consent: Option<bool>,
}

/// Session-only mode and consent. Nothing is written to disk; new turns see
/// the change immediately, a turn already running is not touched.
async fn voice_session(
    State(state): State<AppState>,
    Json(body): Json<VoiceSessionRequest>,
) -> Response {
    let mode = match body.mode.as_deref() {
        None => None,
        Some("local") => Some(RoutingMode::Local),
        Some("hybrid") => Some(RoutingMode::Hybrid),
        Some("cloud") => Some(RoutingMode::Cloud),
        Some(_) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "mode must be local, hybrid or cloud",
                "invalid_request_error",
            )
        }
    };
    state.voice.select(mode, body.cloud_consent);
    state.audit.record(
        "/v1/voice/session",
        "owner",
        Duration::ZERO,
        "ok",
        Some(match body.cloud_consent {
            Some(true) => "consent_granted",
            Some(false) => "consent_revoked",
            None => "mode_selected",
        }),
    );
    Json(voice_session_view(&state)).into_response()
}

fn voice_cloud_configured(state: &AppState) -> bool {
    state.config.routing.mode != RoutingMode::Local
        && state.config.routing.cloud_opt_in
        && state.config.voice_routing.cloud_opt_in
}

/// Short German text for the interface; the code stays the stable field.
fn reason_text(reason: &str) -> &'static str {
    match reason {
        "voice_identity_strict_local_only" => "Strenger Identitätsmodus: nur lokal",
        "voice_user_selected_local" => "Du hast LOCAL gewählt",
        "voice_command_local" => "Befehl wird lokal ausgeführt",
        "voice_local_turn_active" => "Eine lokale Antwort läuft noch",
        "voice_child_handles_locally" => "Lokale Funktion (System, Gedächtnis, Projekt)",
        "voice_child_privacy_local_only" | "voice_outbound_content_local_only" => {
            "Datenschutz: bleibt lokal"
        }
        "voice_cloud_failed_local_fallback" => "Cloud nicht erreichbar: lokal beantwortet",
        "local_mode" => "Lokaler Modus",
        "hybrid_simple_task_local" => "Einfache Anfrage: lokal",
        "hybrid_complex_task_cloud" => "Komplexe Anfrage: Cloud",
        "hybrid_cloud_unavailable_local" | "hybrid_cloud_unavailable_no_provider" => {
            "Cloud nicht verfügbar: lokal"
        }
        "hybrid_cloud_slow_local" => "Cloud langsam: lokal",
        "cloud_mode" => "Cloud-Modus",
        code if code.ends_with("_cloud_mode_blocked") => {
            "Im Cloud-Modus nicht freigegeben: bitte Hybrid oder Lokal wählen"
        }
        "cloud_context_sharing_required" => "Keine Freigabe zum Teilen mit der Cloud",
        "hybrid_context_sharing_required_local" => "Ohne Cloud-Freigabe: lokal",
        "hybrid_followup_local" => "Rückfrage: lokal mit Gesprächskontext",
        "hybrid_context_only_in_cloud" => "Kontext nur in der Cloud vorhanden",
        code if code.starts_with("sensitive_") => "Sensibler Inhalt: bleibt lokal",
        code if code.starts_with("local_system_") => "Systemanfrage: bleibt lokal",
        code if code.starts_with("unclassified_") => "Nicht eindeutig: bleibt lokal",
        _ => "Lokal entschieden",
    }
}

/// The voice side of `/v1/status`: same store and field names as chat routes.
fn record_voice_route(state: &AppState, route: &Value, outcome: &str) {
    if let Ok(mut guard) = state.last_route.lock() {
        *guard = Some(json!({
            "path": "voice",
            "mode": route["mode"],
            "provider": route["provider"],
            "provider_class": route["providerClass"],
            "model": route["model"],
            "reason": route["reason"],
            "outcome": outcome,
        }));
    }
}

fn local_route(state: &AppState, reason: &str) -> VoiceRoute {
    let route = json!({
        "mode": voice_mode(state).as_str(),
        "providerClass": "local",
        "reason": reason,
        "reasonText": reason_text(reason),
    });
    record_voice_route(state, &route, "decided");
    state
        .audit
        .record(VOICE_ROUTE, "jarvis", Duration::ZERO, "local", Some(reason));
    VoiceRoute::Local(Some(route))
}

fn refused_route(state: &AppState, reason: &str) -> VoiceRoute {
    let route = json!({
        "mode": voice_mode(state).as_str(),
        "providerClass": "none",
        "reason": reason,
        "reasonText": reason_text(reason),
    });
    record_voice_route(state, &route, "refused");
    state
        .audit
        .record(VOICE_ROUTE, "jarvis", Duration::ZERO, "refused", Some(reason));
    VoiceRoute::Refused(route)
}

/// Every condition must hold for cloud; anything unclear stays local.
async fn decide_voice_route(
    state: &AppState,
    question: &str,
    external: bool,
    modern: bool,
    allow_cloud_context: bool,
) -> VoiceRoute {
    if !voice_cloud_configured(state) {
        return VoiceRoute::Local(None);
    }
    if state.jarvis.identity_mode() == IdentityMode::Strict {
        // A cloud turn has no child instance, which identity.v1 requires.
        return local_route(state, "voice_identity_strict_local_only");
    }
    if voice_mode(state) == RoutingMode::Local {
        return local_route(state, "voice_user_selected_local");
    }
    // A session grant or revocation outranks what the request says.
    let allow_cloud_context = state.voice.session().1.unwrap_or(allow_cloud_context);
    if external || !modern || question.starts_with('/') {
        return local_route(state, "voice_command_local");
    }
    let Some(reservation) = state.voice.reserve() else {
        return VoiceRoute::Busy;
    };
    // Holding the reservation, no new child turn can start behind our back.
    if state.voice.local_turn_open() {
        return local_route(state, "voice_local_turn_active");
    }
    // The child keeps deterministic, memory, project and hardware requests,
    // and applies its own release filter.
    let preview = state
        .jarvis
        .request_with_identity_async(json!({"op":"preview","text":question}), JARVIS_QUICK_TIMEOUT)
        .await;
    let Ok(preview) = preview else {
        return local_route(state, "voice_child_handles_locally");
    };
    let needs_model = preview.data["targetPath"].as_str() == Some("local_model");
    let privacy_veto = preview.data["externalAllowed"].as_bool() == Some(false);
    let (mut messages, conversation) = state
        .voice
        .context(state.config.voice_routing.cloud_context_pairs);
    // Does JARVIS itself know what a follow-up would refer to?
    let local_has_context = !state.voice.local_copy_missing()
        && (messages.is_empty()
            || preview.data["routing"]["context"]["historyPairs"]
                .as_u64()
                .is_none_or(|pairs| pairs > 0));
    messages.push(Message {
        role: "user".to_string(),
        content: question.to_string(),
    });
    let chat = ChatRequest {
        model: None,
        messages,
        stream: Some(true),
        temperature: None,
        allow_cloud_context,
    };
    // The one routing authority.
    let mut plan = route_plan_with_context(state, &chat, voice_mode(state), local_has_context).await;
    let mut messages = chat.messages;
    if needs_model && plan.mode == RoutingMode::Cloud {
        if matches!(
            plan.content_policy,
            ContentPolicy::Sensitive | ContentPolicy::Unclassified
        ) {
            state.voice.forget_context();
            return refused_route(state, "voice_content_cloud_mode_blocked");
        }
        if !allow_cloud_context {
            return refused_route(state, "cloud_context_sharing_required");
        }
    }
    let cloud_first = plan
        .candidates
        .first()
        .is_some_and(|candidate| candidate.class == ProviderClass::Cloud);
    if !cloud_first {
        // On this path the local model is JARVIS, not a gateway provider.
        let reason = if plan.reason == "cloud_context_sharing_required" {
            "hybrid_context_sharing_required_local"
        } else if plan.reason == "hybrid_simple_task_no_local_provider" {
            if assess_turn(&messages).needs_context {
                "hybrid_followup_local"
            } else {
                "hybrid_simple_task_local"
            }
        } else {
            plan.reason.as_str()
        };
        return local_route(state, reason);
    }
    if !needs_model {
        return local_route(state, "voice_child_handles_locally");
    }
    if privacy_veto {
        if plan.mode == RoutingMode::Cloud {
            return refused_route(state, "voice_child_privacy_cloud_mode_blocked");
        }
        return local_route(state, "voice_child_privacy_local_only");
    }
    // Earlier exchanges leave only when the question actually refers to them.
    if !assess_turn(&messages).needs_context {
        let question = messages.pop();
        messages.clear();
        messages.extend(question);
    }
    messages.insert(
        0,
        Message {
            role: "system".to_string(),
            content: VOICE_SYSTEM_PROMPT.to_string(),
        },
    );
    // Last guard over exactly what would leave the machine.
    if classify_content(&messages) != ContentPolicy::Normal {
        state.voice.forget_context();
        if plan.mode == RoutingMode::Cloud {
            return refused_route(state, "voice_outbound_content_cloud_mode_blocked");
        }
        return local_route(state, "voice_outbound_content_local_only");
    }
    plan.candidates
        .retain(|candidate| candidate.class == ProviderClass::Cloud);
    VoiceRoute::Cloud(Box::new(CloudRoute {
        reservation,
        plan,
        messages,
        conversation,
    }))
}

/// Read-only status and configuration surface for a compact VORTEK UI.
/// Exposes routing configuration, provider health/connection state, current
/// rate-limit counters and the last routing decision. Never contains keys,
/// prompts or response content.
async fn status(State(state): State<AppState>) -> Response {
    let mut providers = Vec::new();
    for (spec, runtime) in state.config.providers.iter().zip(state.providers.iter()) {
        let snapshot = runtime.snapshot().await;
        let health = HealthClass::from_snapshot(
            runtime.configured(),
            &snapshot.status,
            snapshot.open_until.is_some(),
        );
        let class = ProviderClass::from(spec);
        let connection = if !runtime.configured() {
            "unavailable"
        } else if snapshot.open_until.is_some() {
            "cooling_down"
        } else {
            snapshot.status.as_str()
        };
        providers.push(json!({
            "name": spec.name(),
            "model": spec.model(),
            "provider_class": class.as_str(),
            "key_required": runtime.provider().requires_key(),
            "key_present": runtime.provider().key_present(),
            "configured": runtime.configured(),
            "available": runtime.configured(),
            "health": snapshot.status,
            "routing_health": health.as_str(),
            "connection": connection,
            "cooling_down": snapshot.open_until.is_some(),
            "cooldown_until": snapshot.open_until,
            "consecutive_failures": snapshot.consecutive_failures,
            "last_error_at": snapshot.last_error_at,
            "half_open": snapshot.half_open,
            "timeout_hint_ms": runtime.timeout_hint().as_millis() as u64,
        }));
    }
    let usage = state.usage.snapshot();
    let mut requests_today = 0u64;
    let mut prompt_tokens_today = 0u64;
    let mut completion_tokens_today = 0u64;
    let mut total_tokens_today = 0u64;
    for item in usage.models.values() {
        requests_today = requests_today.saturating_add(item.requests);
        prompt_tokens_today = prompt_tokens_today.saturating_add(item.prompt_tokens);
        completion_tokens_today = completion_tokens_today.saturating_add(item.completion_tokens);
        total_tokens_today = total_tokens_today.saturating_add(item.total_tokens);
    }
    let last_route = state
        .last_route
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    Json(json!({
        "service": "ferrum-gateway",
        "bind": "127.0.0.1",
        "read_only": true,
        "routing": {
            "mode": state.config.routing.mode.as_str(),
            "cloud_opt_in": state.config.routing.cloud_opt_in,
            "cloud_context_sharing": "required_per_request",
            "cloud_context_field": "allow_cloud_context",
            "default_model": state.config.default_model(),
        },
        "limits": {
            "request_timeout_ms": state.config.request_timeout.as_millis() as u64,
            "request_budget_ms": state.config.request_budget.as_millis() as u64,
            "provider_cooldown_ms": state.config.provider_cooldown.as_millis() as u64,
            "slow_threshold_ms": state.config.slow_threshold.as_millis() as u64,
            "circuit_failure_threshold": state.config.failure_threshold,
            "approval_ttl_ms": state.config.approval_ttl.as_millis() as u64,
        },
        "rate_limits": {
            "date": usage.date,
            "daily_request_limit": usage.daily_request_limit,
            "daily_token_limit": usage.daily_token_limit,
            "requests_today": requests_today,
            "prompt_tokens_today": prompt_tokens_today,
            "completion_tokens_today": completion_tokens_today,
            "total_tokens_today": total_tokens_today,
            "quota_retry_after_seconds": 60,
            "models": usage.models,
        },
        "providers": providers,
        "voice": voice_session_view(&state),
        "last_route": last_route,
    }))
    .into_response()
}

/// The child reads lines of at most 4096 bytes.
const CHILD_REMEMBER_BYTES: usize = 3900;

fn remember_request(question: &str, answer: &str) -> Value {
    let head = |text: &str, bytes: usize| {
        let mut end = text.len().min(bytes);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text[..end].to_string()
    };
    let question = head(question, 512);
    let mut limit = answer.len();
    loop {
        let request = json!({"op":"remember","question":question,"answer":head(answer, limit)});
        if request.to_string().len() <= CHILD_REMEMBER_BYTES || limit == 0 {
            return request;
        }
        limit = limit * 3 / 4;
    }
}

/// Puts a cloud exchange into the child's local conversation, so a local
/// follow-up can refer to it. Children without the operation are skipped.
async fn share_with_child(state: &AppState, question: &str, answer: &str) -> bool {
    let capable = state
        .jarvis
        .request_with_identity_async(json!({"op":"capabilities"}), JARVIS_QUICK_TIMEOUT)
        .await
        .is_ok_and(|reply| reply.data["contextTurns"].as_u64() >= Some(1));
    capable
        && state
            .jarvis
            .request_with_identity_async(remember_request(question, answer), JARVIS_QUICK_TIMEOUT)
            .await
            .is_ok()
}

enum CloudEnd {
    /// Answer delivered.
    Done,
    /// Cancelled or client gone.
    Cancelled,
    /// Failed; `spoke` forbids a fallback that would answer twice.
    Failed { spoke: bool, reason: &'static str },
}

/// Waits for `future`, the deadline, a cancel or a vanished client.
async fn guarded<F: std::future::Future>(
    turn: &mut CloudTurn,
    tx: &tokio::sync::mpsc::Sender<Value>,
    limit: Duration,
    future: F,
) -> Result<F::Output, CloudEnd> {
    tokio::select! {
        biased;
        _ = turn.cancelled() => Err(CloudEnd::Cancelled),
        _ = tx.closed() => Err(CloudEnd::Cancelled),
        result = tokio::time::timeout(limit, future) => result
            .map_err(|_| CloudEnd::Failed { spoke: false, reason: "cloud_timeout" }),
    }
}

async fn run_cloud_turn(
    state: AppState,
    cloud: Box<CloudRoute>,
    question: String,
    voice_flag: bool,
    tx: tokio::sync::mpsc::Sender<Value>,
    stream_id: String,
) {
    let CloudRoute {
        reservation,
        plan,
        messages,
        conversation,
    } = *cloud;
    let (turn_id, ask_seq) = match state.jarvis.reserve_turn() {
        Ok(turn) => turn,
        Err(error) => {
            let envelope = assistant_error_value(
                &stream_id,
                error.contract_code(),
                error.message(),
                None,
                false,
                error.dispatch_evidence(),
                false,
                error.detail(),
            );
            let _ = tx.send(envelope).await;
            return;
        }
    };
    // Owns the slot; declared before any provider stream.
    let mut turn = reservation.activate(turn_id);
    let turn_ref = jarvis_identity::turn_ref(state.jarvis.gateway_instance_id(), None, turn_id, ask_seq);
    let chat = ChatRequest {
        model: None,
        messages,
        stream: Some(true),
        temperature: None,
        // Reached only with the caller's consent (see `decide_voice_route`).
        allow_cloud_context: true,
    };
    let prompt_tokens = chat
        .messages
        .iter()
        .map(|message| estimate_tokens(&message.content) as u64)
        .sum();
    let deadline = Instant::now() + state.config.request_budget;
    let mut failure = "no_cloud_provider_available";
    let mut spoke = false;
    let mut cancelled = false;

    for (runtime, _) in candidate_runtimes(&state, &plan) {
        let provider = runtime.provider();
        if state.usage.begin_request(provider.model(), prompt_tokens).is_err() {
            failure = "voice_cloud_quota_exhausted";
            break;
        }
        let probe = match runtime.admit().await {
            Admission::Skipped { .. } => continue,
            Admission::Allowed { probe } => probe,
        };
        let route = json!({
            "path": "ONLINE",
            "mode": plan.mode.as_str(),
            "providerClass": "cloud",
            "provider": provider.name(),
            "model": provider.model(),
            "reason": plan.reason,
            "reasonText": reason_text(&plan.reason),
            "conversationId": format!("cloud-{conversation}"),
        });
        record_voice_route(&state, &route, "decided");
        // Announced before connecting so the caller can cancel this turn.
        let meta = json!({
            "state": "thinking", "phase": "THINKING", "detail": "cloud",
            "turn": turn_id, "turnRef": turn_ref, "backend": "cloud",
            "provider": provider.name(), "model": provider.model(),
            "routing": route, "gatewayRouting": route,
        });
        if tx.send(contract::envelope("assistant.state", &stream_id, meta)).await.is_err() {
            cancelled = true;
            break;
        }
        let started = Instant::now();
        let limit = provider
            .timeout_hint()
            .unwrap_or(state.config.request_timeout)
            .min(deadline.saturating_duration_since(started));
        let mut answer = String::new();
        let mut upstream_error: Option<ProviderError> = None;
        let end = async {
            let mut upstream = match guarded(&mut turn, &tx, limit, provider.stream(&chat)).await? {
                Ok(upstream) => upstream,
                Err(error) => {
                    upstream_error = Some(error);
                    return Err(CloudEnd::Failed { spoke: false, reason: "cloud_error" });
                }
            };
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let wait = if answer.is_empty() { limit.min(remaining) } else { remaining };
                let next = guarded(&mut turn, &tx, wait, upstream.next())
                    .await
                    .map_err(|end| match end {
                        CloudEnd::Failed { reason, .. } => CloudEnd::Failed {
                            spoke: !answer.is_empty(),
                            reason,
                        },
                        other => other,
                    })?;
                match next {
                    Some(Ok(chunk)) if chunk.content.is_empty() => {}
                    Some(Ok(chunk)) => {
                        if answer.is_empty() {
                            let meta = json!({"state":"speaking","phase":"RESPONDING","turn":turn_id,"turnRef":turn_ref});
                            if tx.send(contract::envelope("assistant.state", &stream_id, meta)).await.is_err() {
                                return Err(CloudEnd::Cancelled);
                            }
                        }
                        answer.push_str(&chunk.content);
                        let data = json!({"text": chunk.content, "turnRef": turn_ref});
                        if tx.send(contract::envelope("assistant.delta", &stream_id, data)).await.is_err() {
                            return Err(CloudEnd::Cancelled);
                        }
                    }
                    Some(Err(error)) => {
                        upstream_error = Some(error);
                        return Err(CloudEnd::Failed { spoke: !answer.is_empty(), reason: "cloud_error" })
                    }
                    None if answer.is_empty() => {
                        return Err(CloudEnd::Failed { spoke: false, reason: "cloud_empty_answer" })
                    }
                    None => return Ok(CloudEnd::Done),
                }
            }
        }
        .await
        .unwrap_or_else(|end| end);
        if !answer.is_empty() {
            state
                .usage
                .add_completion(provider.model(), estimate_tokens(&answer) as u64);
        }
        match end {
            CloudEnd::Done => {
                runtime.record_success(probe, started.elapsed()).await;
                state
                    .audit
                    .record(VOICE_ROUTE, provider.name(), started.elapsed(), "ok", Some(&plan.reason));
                state.voice.remember_cloud_exchange(&question, &answer);
                // Still holding the turn, so the next local turn sees it.
                let shared = share_with_child(&state, &question, &answer).await;
                if !shared {
                    state.voice.mark_local_copy_missing();
                }
                let mut route = route;
                route["localContext"] = json!(shared);
                record_voice_route(&state, &route, "ok");
                let data = json!({
                    "text": answer, "kind": "cloud_chat", "trusted": false, "backend": "cloud",
                    "provider": provider.name(), "model": provider.model(),
                    "routing": route, "gatewayRouting": route, "turnRef": turn_ref,
                });
                drop(turn);
                let _ = tx.send(contract::envelope("assistant.done", &stream_id, data)).await;
                return;
            }
            CloudEnd::Cancelled => {
                record_voice_route(&state, &route, "cancelled");
                state
                    .audit
                    .record(VOICE_ROUTE, provider.name(), started.elapsed(), "cancelled", None);
                cancelled = true;
                break;
            }
            CloudEnd::Failed { spoke: partial, reason } => {
                let mut reason = reason;
                match &upstream_error {
                    Some(error) => {
                        record_provider_error(&runtime, probe, error).await;
                        if rate_limit_retry_after(error).is_some() {
                            reason = "cloud_rate_limited";
                        }
                    }
                    None => runtime.record_failure(probe).await,
                }
                state
                    .audit
                    .record(VOICE_ROUTE, provider.name(), started.elapsed(), "error", Some(reason));
                record_voice_route(&state, &route, "error");
                failure = reason;
                if partial {
                    spoke = true;
                    break;
                }
            }
        }
    }

    // Local fallback exists in HYBRID only (as for /v1/chat), and only while
    // nothing has been spoken.
    if !cancelled && !spoke && plan.mode == RoutingMode::Hybrid {
        let bridge = state.jarvis.clone();
        let voice = state.voice.clone();
        let route = json!({
            "mode": plan.mode.as_str(), "providerClass": "local",
            "reason": "voice_cloud_failed_local_fallback", "cloudFailure": failure,
            "reasonText": reason_text("voice_cloud_failed_local_fallback"),
        });
        record_voice_route(&state, &route, "decided");
        let dispatch_tx = tx.clone();
        let dispatch_id = stream_id.clone();
        let handed_over = tokio::task::spawn_blocking(move || {
            let dispatched = voice.hand_over(turn, || {
                bridge.ask_with_turn(&question, false, voice_flag, Some((turn_id, ask_seq)))
            });
            match dispatched {
                Some(Ok(ask)) => {
                    relay_child(ask, dispatch_tx, dispatch_id, Some(route), false);
                    Ok(())
                }
                Some(Err(error)) => Err(Some(error)),
                None => Err(None),
            }
        })
        .await;
        match handed_over {
            Ok(Ok(())) => return,
            Ok(Err(Some(error))) => {
                let envelope = assistant_error_value(
                    &stream_id,
                    error.contract_code(),
                    error.message(),
                    Some(turn_ref),
                    false,
                    error.dispatch_evidence(),
                    false,
                    error.detail(),
                );
                let _ = tx.send(envelope).await;
                return;
            }
            _ => cancelled = true,
        }
    } else {
        drop(turn);
    }
    let (code, message) = if cancelled {
        ("cancelled", "Anfrage abgebrochen.")
    } else {
        ("all_providers_failed", "Der Cloud-Anbieter konnte nicht antworten.")
    };
    let mut envelope = assistant_error_value(
        &stream_id,
        code,
        message.to_string(),
        Some(turn_ref),
        true,
        DispatchEvidence::Unknown,
        false,
        None,
    );
    envelope["data"]["routingFailure"] = json!(failure);
    let _ = tx.send(envelope).await;
}

async fn not_found() -> Response {
    error_json(
        StatusCode::NOT_FOUND,
        "not_found",
        "Route not found",
        "invalid_request_error",
    )
}

async fn chat_completions(State(state): State<AppState>, request: Request) -> Response {
    chat_request(state, request, false).await
}

async fn local_chat_completions(State(state): State<AppState>, request: Request) -> Response {
    chat_request(state, request, true).await
}

async fn chat_request(state: AppState, request: Request, local_only: bool) -> Response {
    if let Some(length) = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
    {
        if length > state.config.max_request_bytes {
            return too_large();
        }
    }

    let body = match to_bytes(request.into_body(), state.config.max_request_bytes).await {
        Ok(body) => body,
        Err(_) => return too_large(),
    };
    let chat: ChatRequest = match serde_json::from_slice(&body) {
        Ok(chat) => chat,
        Err(error) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                &format!("Request body is not valid JSON: {error}"),
                "invalid_request_error",
            )
        }
    };
    if chat.messages.is_empty() {
        return error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "messages must contain at least one message",
            "invalid_request_error",
        );
    }
    if chat
        .messages
        .iter()
        .any(|message| message.role.trim().is_empty())
    {
        return error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "every message needs a non-empty role",
            "invalid_request_error",
        );
    }

    let prompt = chat
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let prompt_tokens = estimate_tokens(&prompt) as u64;
    let usage_model = chat
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| state.config.default_model());
    if let Err(limit) = state.usage.begin_request(&usage_model, prompt_tokens) {
        return too_many(&limit);
    }

    // Per request: the state clone carries the restriction into routing.
    let state = AppState { local_only, ..state };
    if chat.stream.unwrap_or(false) {
        stream_response(state, chat).await
    } else {
        complete_response(state, chat).await
    }
}

async fn route_plan_for(state: &AppState, chat: &ChatRequest) -> RoutePlan {
    // The session can only narrow API requests: LOCAL and a revocation apply
    // here too, a session grant never replaces the request's own consent.
    let (mode, consent) = state.voice.session();
    let mode = if mode == Some(RoutingMode::Local) {
        RoutingMode::Local
    } else {
        state.config.routing.mode
    };
    if consent == Some(false) && chat.allow_cloud_context {
        let mut chat = chat.clone();
        chat.allow_cloud_context = false;
        return route_plan_with_context(state, &chat, mode, true).await;
    }
    route_plan_with_context(state, chat, mode, true).await
}

async fn route_plan_with_context(
    state: &AppState,
    chat: &ChatRequest,
    mode: RoutingMode,
    local_has_context: bool,
) -> RoutePlan {
    let mut infos = Vec::new();
    for (spec, runtime) in state.config.providers.iter().zip(state.providers.iter()) {
        let snapshot = runtime.snapshot().await;
        let health = HealthClass::from_snapshot(
            runtime.configured(),
            &snapshot.status,
            snapshot.open_until.is_some(),
        );
        infos.push(ProviderInfo::from_spec(spec, runtime.configured(), health));
    }
    let mode = if state.local_only {
        RoutingMode::Local
    } else {
        mode
    };
    plan_route_for_turn(
        mode,
        state.config.routing.cloud_opt_in,
        chat.allow_cloud_context,
        chat.model.as_deref(),
        &chat.messages,
        &infos,
        local_has_context,
    )
}

fn candidate_runtimes(
    state: &AppState,
    plan: &RoutePlan,
) -> Vec<(Arc<ProviderRuntime>, ProviderClass)> {
    plan.candidates
        .iter()
        .filter_map(|candidate| {
            state
                .providers
                .iter()
                .find(|runtime| runtime.provider().name() == candidate.name)
                .map(|runtime| (runtime.clone(), candidate.class))
        })
        .collect()
}

fn route_metadata(
    plan: &RoutePlan,
    provider: Option<&str>,
    provider_class: Option<ProviderClass>,
    model: Option<&str>,
) -> Value {
    json!({
        "mode": plan.mode.as_str(),
        "provider": provider,
        "provider_class": provider_class.map(ProviderClass::as_str),
        "model": model,
        "reason": plan.reason,
        "content_policy": plan.content_policy.as_str(),
        "complex": plan.complex,
        "candidates": plan.candidate_names(),
    })
}

fn store_last_route(state: &AppState, plan: &RoutePlan, provider: Option<&str>, class: Option<ProviderClass>, model: Option<&str>, outcome: &str) {
    let mut route = route_metadata(plan, provider, class, model);
    route["outcome"] = json!(outcome);
    if let Ok(mut guard) = state.last_route.lock() {
        *guard = Some(route);
    }
}

/// Detect an upstream HTTP 429 / rate-limit error and extract an optional
/// Retry-After duration (seconds, capped at one hour) from the error text.
fn rate_limit_retry_after(error: &ProviderError) -> Option<Option<Duration>> {
    let ProviderError::Http { status, body } = error else {
        return None;
    };
    if *status != 429 && !body.contains("rate_limited") {
        return None;
    }
    Some(parse_retry_after(body))
}

fn parse_retry_after(body: &str) -> Option<Duration> {
    const MARKER: &str = "retry_after=";
    let start = body.find(MARKER)? + MARKER.len();
    let digits: String = body[start..]
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    let seconds: u64 = digits.parse().ok()?;
    if seconds == 0 {
        return None;
    }
    Some(Duration::from_secs(seconds.min(3600)))
}

async fn record_provider_error(
    runtime: &ProviderRuntime,
    probe: bool,
    error: &ProviderError,
) {
    if let Some(retry_after) = rate_limit_retry_after(error) {
        runtime.record_rate_limit(probe, retry_after).await;
    } else {
        runtime.record_failure(probe).await;
    }
}

fn set_route_headers(response: &mut Response, plan: &RoutePlan) {
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(plan.mode.as_str()) {
        headers.insert("x-ferrum-routing-mode", value);
    }
    if let Ok(value) = HeaderValue::from_str(&plan.reason) {
        headers.insert("x-ferrum-routing-reason", value);
    }
}

async fn complete_response(state: AppState, chat: ChatRequest) -> Response {
    let budget = state.config.request_budget;
    let deadline = Instant::now() + budget;
    let plan = route_plan_for(&state, &chat).await;
    let candidates = candidate_runtimes(&state, &plan);
    let mut last_reason = if candidates.is_empty() {
        format!("routing policy: {}", plan.reason)
    } else {
        "no provider attempted".to_string()
    };
    let mut attempted = false;
    let mut budget_exceeded = false;
    for (runtime, provider_class) in candidates {
        let runtime = runtime.as_ref();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            budget_exceeded = true;
            last_reason = format!("request budget of {} ms exceeded", budget.as_millis());
            break;
        }
        let provider = runtime.provider();
        let probe = match runtime.admit().await {
            Admission::Skipped { reason } => {
                state.audit.record(
                    ROUTE,
                    provider.name(),
                    Duration::ZERO,
                    "skipped",
                    Some(&reason),
                );
                last_reason = reason;
                continue;
            }
            Admission::Allowed { probe } => probe,
        };
        attempted = true;
        let timeout = provider
            .timeout_hint()
            .unwrap_or(state.config.request_timeout)
            .min(remaining);
        let attempt_start = Instant::now();
        match tokio::time::timeout(timeout, provider.complete(&chat)).await {
            Ok(Ok(response)) => {
                runtime
                    .record_success(probe, attempt_start.elapsed())
                    .await;
                state
                    .usage
                    .add_completion(&response.model, estimate_tokens(&response.content) as u64);
                state.audit.record(
                    ROUTE,
                    provider.name(),
                    attempt_start.elapsed(),
                    "ok",
                    None,
                );
                return completion_response(
                    &state,
                    &chat,
                    &response,
                    provider.name(),
                    &plan,
                    provider_class,
                );
            }
            Ok(Err(error)) => {
                record_provider_error(runtime, probe, &error).await;
                last_reason = error.to_string();
                state.audit.record(
                    ROUTE,
                    provider.name(),
                    attempt_start.elapsed(),
                    "error",
                    Some(&last_reason),
                );
            }
            Err(_) => {
                runtime.record_failure(probe).await;
                last_reason = format!(
                    "provider {} timed out after {} ms",
                    provider.name(),
                    timeout.as_millis()
                );
                state.audit.record(
                    ROUTE,
                    provider.name(),
                    attempt_start.elapsed(),
                    "timeout",
                    Some(&last_reason),
                );
            }
        }
    }

    if !budget_exceeded && Instant::now() >= deadline {
        budget_exceeded = true;
        last_reason = format!("request budget of {} ms exceeded", budget.as_millis());
    }
    if budget_exceeded {
        let mut response = error_json(
            StatusCode::GATEWAY_TIMEOUT,
            "request_budget_exceeded",
            &format!(
                "Request budget of {} ms exceeded. Last reason: {last_reason}",
                budget.as_millis()
            ),
            "provider_error",
        );
        store_last_route(&state, &plan, None, None, None, "error");
        set_route_headers(&mut response, &plan);
        return response;
    }
    let mut response = if attempted {
        error_json(
            StatusCode::BAD_GATEWAY,
            "all_providers_failed",
            &format!("All providers failed. Last reason: {last_reason}"),
            "provider_error",
        )
    } else {
        error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_provider_available",
            &format!("No provider available. Last reason: {last_reason}"),
            "provider_error",
        )
    };
    store_last_route(&state, &plan, None, None, None, "error");
    set_route_headers(&mut response, &plan);
    response
}

fn completion_response(
    state: &AppState,
    request: &ChatRequest,
    response: &ChatResponse,
    provider_name: &str,
    plan: &RoutePlan,
    provider_class: ProviderClass,
) -> Response {
    let prompt = request
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let prompt_tokens = estimate_tokens(&prompt);
    let completion_tokens = estimate_tokens(&response.content);
    let route = route_metadata(
        plan,
        Some(provider_name),
        Some(provider_class),
        Some(&response.model),
    );
    store_last_route(
        state,
        plan,
        Some(provider_name),
        Some(provider_class),
        Some(&response.model),
        "ok",
    );
    let body = json!({
        "id": format!("chatcmpl-ferrum-{}", now_millis()),
        "object": "chat.completion",
        "created": now_secs(),
        "model": response.model,
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": response.content
            },
            "finish_reason": response.finish_reason
        }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens
        },
        "ferrum": route
    });
    let mut output = Json(body).into_response();
    set_route_headers(&mut output, plan);
    let headers = output.headers_mut();
    if let Ok(value) = HeaderValue::from_str(provider_name) {
        headers.insert("x-ferrum-provider", value);
    }
    if let Ok(value) = HeaderValue::from_str(provider_class.as_str()) {
        headers.insert("x-ferrum-provider-class", value);
    }
    if let Ok(value) = HeaderValue::from_str(&response.model) {
        headers.insert("x-ferrum-model", value);
    }
    output
}

async fn stream_response(state: AppState, chat: ChatRequest) -> Response {
    let id = format!("chatcmpl-ferrum-{}", now_millis());
    let created = now_secs();
    let budget = state.config.request_budget;
    let fallback_model = chat
        .model
        .clone()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| state.config.default_model());
    let plan = route_plan_for(&state, &chat).await;
    let candidates = candidate_runtimes(&state, &plan);
    let stream_plan = plan.clone();

    let stream = stream! {
        let deadline = Instant::now() + budget;
        let mut last_reason = if candidates.is_empty() {
            format!("routing policy: {}", stream_plan.reason)
        } else {
            "no provider attempted".to_string()
        };
        let mut attempted = false;
        let mut budget_exceeded = false;
        for (runtime, provider_class) in candidates {
            let runtime = runtime.as_ref();
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                last_reason = format!("request budget of {} ms exceeded", budget.as_millis());
                break;
            }
            let provider = runtime.provider();
            let probe = match runtime.admit().await {
                Admission::Skipped { reason } => {
                    state.audit.record(
                        ROUTE,
                        provider.name(),
                        Duration::ZERO,
                        "skipped",
                        Some(&reason),
                    );
                    last_reason = reason;
                    continue;
                }
                Admission::Allowed { probe } => probe,
            };
            attempted = true;
            let timeout = provider
                .timeout_hint()
                .unwrap_or(state.config.request_timeout)
                .min(remaining);
            let attempt_start = Instant::now();
            match tokio::time::timeout(timeout, provider.stream(&chat)).await {
                Ok(Ok(mut provider_stream)) => {
                    match tokio::time::timeout(timeout, provider_stream.next()).await {
                        Ok(Some(Ok(first))) => {
                            runtime
                                .record_success(probe, attempt_start.elapsed())
                                .await;
                            state.audit.record(
                                ROUTE,
                                provider.name(),
                                attempt_start.elapsed(),
                                "ok",
                                None,
                            );
                            let model = provider.model().to_string();
                            let mut completion = first.content.clone();
                            let route = route_metadata(
                                &stream_plan,
                                Some(provider.name()),
                                Some(provider_class),
                                Some(&model),
                            );
                            store_last_route(
                                &state,
                                &stream_plan,
                                Some(provider.name()),
                                Some(provider_class),
                                Some(&model),
                                "ok",
                            );
                            yield Ok::<Event, Infallible>(Event::default().data(
                                role_chunk(&id, created, &model, Some(&route)),
                            ));
                            yield Ok(Event::default().data(content_chunk(
                                &id,
                                created,
                                &model,
                                &first.content,
                            )));
                            let mut late_error: Option<String> = None;
                            loop {
                                let remaining =
                                    deadline.saturating_duration_since(Instant::now());
                                if remaining.is_zero() {
                                    budget_exceeded = true;
                                    late_error = Some(format!(
                                        "request budget of {} ms exceeded during stream",
                                        budget.as_millis()
                                    ));
                                    break;
                                }
                                match tokio::time::timeout(
                                    remaining,
                                    provider_stream.next(),
                                )
                                .await
                                {
                                    Ok(Some(Ok(chunk))) => {
                                        if !chunk.content.is_empty() {
                                            completion.push_str(&chunk.content);
                                            yield Ok(Event::default().data(content_chunk(
                                                &id,
                                                created,
                                                &model,
                                                &chunk.content,
                                            )));
                                        }
                                    }
                                    Ok(Some(Err(error))) => {
                                        late_error = Some(error.to_string());
                                        break;
                                    }
                                    Ok(None) => break,
                                    Err(_) => {
                                        budget_exceeded = true;
                                        late_error = Some(format!(
                                            "request budget of {} ms exceeded during stream",
                                            budget.as_millis()
                                        ));
                                        break;
                                    }
                                }
                            }
                            state.usage.add_completion(
                                &model,
                                estimate_tokens(&completion) as u64,
                            );
                            if let Some(reason) = late_error {
                                state.audit.record(
                                    ROUTE,
                                    provider.name(),
                                    attempt_start.elapsed(),
                                    if budget_exceeded { "timeout" } else { "error" },
                                    Some(&reason),
                                );
                                yield Ok(Event::default().data(error_chunk(
                                    &id,
                                    created,
                                    &model,
                                    &reason,
                                    Some(&route),
                                )));
                            }
                            yield Ok(Event::default().data(finish_chunk(
                                &id,
                                created,
                                &model,
                                Some(&route),
                            )));
                            yield Ok(Event::default().data("[DONE]"));
                            return;
                        }
                        Ok(Some(Err(error))) => {
                            record_provider_error(runtime, probe, &error).await;
                            last_reason = error.to_string();
                            state.audit.record(
                                ROUTE,
                                provider.name(),
                                attempt_start.elapsed(),
                                "error",
                                Some(&last_reason),
                            );
                        }
                        Ok(None) => {
                            runtime.record_failure(probe).await;
                            last_reason = format!(
                                "provider {} returned an empty stream",
                                provider.name()
                            );
                            state.audit.record(
                                ROUTE,
                                provider.name(),
                                attempt_start.elapsed(),
                                "error",
                                Some(&last_reason),
                            );
                        }
                        Err(_) => {
                            runtime.record_failure(probe).await;
                            last_reason = format!(
                                "provider {} timed out after {} ms",
                                provider.name(),
                                timeout.as_millis()
                            );
                            state.audit.record(
                                ROUTE,
                                provider.name(),
                                attempt_start.elapsed(),
                                "timeout",
                                Some(&last_reason),
                            );
                        }
                    }
                }
                Ok(Err(error)) => {
                    record_provider_error(runtime, probe, &error).await;
                    last_reason = error.to_string();
                    state.audit.record(
                        ROUTE,
                        provider.name(),
                        attempt_start.elapsed(),
                        "error",
                        Some(&last_reason),
                    );
                }
                Err(_) => {
                    runtime.record_failure(probe).await;
                    last_reason = format!(
                        "provider {} timed out after {} ms",
                        provider.name(),
                        timeout.as_millis()
                    );
                    state.audit.record(
                        ROUTE,
                        provider.name(),
                        attempt_start.elapsed(),
                        "timeout",
                        Some(&last_reason),
                    );
                }
            }
        }

        if Instant::now() >= deadline {
            last_reason = format!("request budget of {} ms exceeded", budget.as_millis());
        }
        let final_reason = if attempted {
            last_reason
        } else {
            format!("No provider available: {last_reason}")
        };
        let route = route_metadata(&stream_plan, None, None, None);
        store_last_route(&state, &stream_plan, None, None, None, "error");
        yield Ok(Event::default().data(error_chunk(
            &id,
            created,
            &fallback_model,
            &final_reason,
            Some(&route),
        )));
        yield Ok(Event::default().data("[DONE]"));
    };

    let mut response = Sse::new(stream).into_response();
    set_route_headers(&mut response, &plan);
    response
}

fn role_chunk(id: &str, created: u64, model: &str, route: Option<&Value>) -> String {
    chunk_json(
        id,
        created,
        model,
        json!({"role": "assistant"}),
        Value::Null,
        route,
    )
}

fn content_chunk(id: &str, created: u64, model: &str, content: &str) -> String {
    chunk_json(
        id,
        created,
        model,
        json!({"content": content}),
        Value::Null,
        None,
    )
}

fn finish_chunk(id: &str, created: u64, model: &str, route: Option<&Value>) -> String {
    chunk_json(id, created, model, json!({}), json!("stop"), route)
}

fn chunk_json(
    id: &str,
    created: u64,
    model: &str,
    delta: Value,
    finish_reason: Value,
    route: Option<&Value>,
) -> String {
    let mut value = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason
        }]
    });
    if let Some(route) = route {
        value["ferrum"] = route.clone();
    }
    value.to_string()
}

fn error_chunk(
    id: &str,
    created: u64,
    model: &str,
    reason: &str,
    route: Option<&Value>,
) -> String {
    let mut value = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "error": {
            "message": reason,
            "type": "provider_error",
            "code": "all_providers_failed"
        }
    });
    if let Some(route) = route {
        value["ferrum"] = route.clone();
    }
    value.to_string()
}

fn too_many(limit: &LimitError) -> Response {
    let mut response = error_json(
        StatusCode::TOO_MANY_REQUESTS,
        "daily_limit_exceeded",
        &limit.message(),
        "rate_limit_error",
    );
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    response
}

fn error_json(status: StatusCode, code: &str, message: &str, kind: &str) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "message": message,
                "type": kind,
                "code": code
            }
        })),
    )
        .into_response()
}

fn too_large() -> Response {
    error_json(
        StatusCode::PAYLOAD_TOO_LARGE,
        "request_too_large",
        "Request body exceeds the configured limit",
        "invalid_request_error",
    )
}

fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4).max(1)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis()
}

#[cfg(test)]
mod g1b_gateway_tests {
    use super::*;
    use crate::jarvis::{JarvisChild, JarvisConfig};
    use std::{
        io,
        path::PathBuf,
        sync::{
            mpsc::{self, Sender},
            Arc, Mutex,
        },
        thread,
        time::Instant,
    };

    struct SilentChild {
        writes: Arc<Mutex<Vec<Value>>>,
        _lines: Sender<String>,
    }

    impl JarvisChild for SilentChild {
        fn write_line(&mut self, line: &str) -> io::Result<()> {
            let value: Value = serde_json::from_str(line)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            self.writes.lock().unwrap().push(value);
            Ok(())
        }

        fn kill(&mut self) {}
    }

    #[test]
    fn non_streaming_collect_ask_timeout_submits_cleanup() {
        let writes = Arc::new(Mutex::new(Vec::<Value>::new()));
        let writes_for_spawn = writes.clone();
        let config = JarvisConfig {
            enabled: true,
            binary: Some(PathBuf::from("mock-jarvis")),
            personal: false,
            allow_fcc: false,
            identity_mode: IdentityMode::Strict,
        };
        let bridge = JarvisBridge::with_spawner(
            config,
            Arc::new(move || {
                let (tx, rx) = mpsc::channel::<String>();
                Ok((
                    Box::new(SilentChild {
                        writes: writes_for_spawn.clone(),
                        _lines: tx,
                    }) as Box<dyn JarvisChild>,
                    rx,
                ))
            }),
        );
        let failure = collect_ask(&VoiceRouter::default(), &bridge, "timeout", false, Duration::from_millis(25))
            .err()
            .expect("collect_ask must time out");
        assert!(matches!(failure.error, BridgeError::Timeout));
        assert!(failure.dispatched);
        assert_eq!(failure.evidence, DispatchEvidence::Unknown);
        assert!(failure.uncertain);
        let reference = failure.turn_ref.expect("turnRef present after dispatch");
        let turn = reference["turn"].as_u64().unwrap() as u32;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let has_cancel = writes
                .lock()
                .unwrap()
                .iter()
                .any(|item| item["op"] == "cancel" && item["target"] == turn);
            if has_cancel {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let cancel_count = writes
            .lock()
            .unwrap()
            .iter()
            .filter(|item| item["op"] == "cancel" && item["target"] == turn)
            .count();
        assert_eq!(cancel_count, 1);
        assert_eq!(
            writes
                .lock()
                .unwrap()
                .iter()
                .filter(|item| item["op"] == "ask")
                .count(),
            1
        );
    }
}

#[cfg(test)]
mod hf01_gateway_tests {
    use super::*;
    use crate::{
        config::{Config, ProviderSpec},
        jarvis::{JarvisChild, JarvisConfig},
        providers::mock::MockBehavior,
    };
    use axum::{
        body::Body,
        http::{header, Method, Request},
    };
    use http_body_util::BodyExt;
    use std::{
        io,
        path::PathBuf,
        sync::{
            atomic::{AtomicU32, Ordering},
            mpsc::{self, Sender},
            Condvar, Mutex,
        },
        thread,
        time::{Duration, Instant},
    };
    use tower::ServiceExt;

    type Behavior = Arc<dyn Fn(&Value) -> Vec<Value> + Send + Sync>;

    struct GwFake {
        spawns: AtomicU32,
        writes: Mutex<Vec<Value>>,
        cv: Condvar,
        lines_tx: Mutex<Option<Sender<String>>>,
        behavior: Mutex<Behavior>,
    }

    impl GwFake {
        fn new(behavior: Behavior) -> Arc<Self> {
            Arc::new(Self {
                spawns: AtomicU32::new(0),
                writes: Mutex::new(Vec::new()),
                cv: Condvar::new(),
                lines_tx: Mutex::new(None),
                behavior: Mutex::new(behavior),
            })
        }

        fn spawner(self: &Arc<Self>) -> Arc<jarvis::Spawner> {
            let fake = self.clone();
            Arc::new(move || {
                fake.spawns.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = mpsc::channel::<String>();
                *fake.lines_tx.lock().unwrap() = Some(tx);
                Ok((
                    Box::new(GwChild { fake: fake.clone() }) as Box<dyn JarvisChild>,
                    rx,
                ))
            })
        }

        fn close_stdout(&self) {
            let _ = self.lines_tx.lock().unwrap().take();
        }

        fn wait_ask(&self, text: &str, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            let mut guard = self.writes.lock().unwrap();
            loop {
                if guard
                    .iter()
                    .any(|item| item["op"] == "ask" && item["text"] == text)
                {
                    return true;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return false;
                }
                let (next, result) = self.cv.wait_timeout(guard, remaining).unwrap();
                guard = next;
                if result.timed_out() {
                    return guard
                        .iter()
                        .any(|item| item["op"] == "ask" && item["text"] == text);
                }
            }
        }
    }

    struct GwChild {
        fake: Arc<GwFake>,
    }

    impl JarvisChild for GwChild {
        fn write_line(&mut self, line: &str) -> io::Result<()> {
            let request: Value = serde_json::from_str(line)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            self.fake.writes.lock().unwrap().push(request.clone());
            self.fake.cv.notify_all();
            let events = {
                let behavior = self.fake.behavior.lock().unwrap().clone();
                behavior(&request)
            };
            if let Some(tx) = self.fake.lines_tx.lock().unwrap().clone() {
                for event in events {
                    let line = json!({
                        "id": request.get("id").cloned().unwrap_or(json!(0)),
                        "event": event["event"],
                        "data": event["data"]
                    })
                    .to_string();
                    let _ = tx.send(line);
                }
            }
            Ok(())
        }

        fn kill(&mut self) {}
    }

    fn normal_behavior(request: &Value) -> Vec<Value> {
        match request["op"].as_str().unwrap_or("") {
            "ask" => vec![
                json!({"event": "start", "data": {"kind": "local_chat"}}),
                json!({"event": "delta", "data": {"text": "ok"}}),
                json!({"event": "done", "data": {"kind": "local_chat"}}),
            ],
            "cancel" => vec![json!({"event": "done", "data": {}})],
            _ => vec![json!({"event": "done", "data": {
                "protocol": "e01b-stdio/1", "connected": true, "mode": "ECO",
                "active": null, "state": "ready"
            }})],
        }
    }

    fn test_config() -> Config {
        let mut config = Config::for_test(
            "test-token",
            vec![ProviderSpec::Mock {
                name: "mock".to_string(),
                model: "ferrum-mock-1".to_string(),
                behavior: MockBehavior::Success,
                delay: Duration::ZERO,
                timeout: None,
            }],
            8192,
            Duration::from_millis(1000),
        );
        config.jarvis = JarvisConfig {
            enabled: true,
            binary: Some(PathBuf::from("mock-jarvis")),
            personal: false,
            allow_fcc: false,
            identity_mode: IdentityMode::Strict,
        };
        config
    }

    fn test_app(fake: &Arc<GwFake>) -> (Router, JarvisBridge) {
        let config = test_config();
        let bridge = JarvisBridge::with_spawner(config.jarvis.clone(), fake.spawner());
        let app = build_router_with_jarvis(config, bridge.clone()).unwrap();
        (app, bridge)
    }

    fn http_request(method: Method, uri: &str, body: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, "Bearer test-token");
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        builder
            .body(match body {
                Some(body) => Body::from(body.to_string()),
                None => Body::empty(),
            })
            .unwrap()
    }

    async fn response_text(response: axum::response::Response) -> String {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while !predicate() {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        true
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hf01_status_reply_identity_is_bound_to_answering_child() {
        let fake = GwFake::new(Arc::new(|request: &Value| {
            if request["op"] == "ask" && request["text"] == "keep" {
                Vec::new()
            } else {
                normal_behavior(request)
            }
        }));
        let (app, bridge) = test_app(&fake);
        let keep = bridge.ask("keep", false).unwrap();
        assert!(fake.wait_ask("keep", Duration::from_secs(2)));
        let (ready_tx, mut ready_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        *STATUS_REPLY_HOOK.lock().unwrap() = Some(Arc::new(move || {
            let _ = ready_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        }));
        let app_for_task = app.clone();
        let task = tokio::spawn(async move {
            app_for_task
                .oneshot(http_request(Method::GET, "/v1/jarvis/status?probe=1", None))
                .await
                .unwrap()
        });
        ready_rx.recv().await.expect("status reply hook reached");
        let old_child = bridge.current_jarvis_instance_id().unwrap();
        fake.close_stdout();
        assert!(wait_until(
            || bridge.current_jarvis_instance_id().is_none(),
            Duration::from_secs(2)
        ));
        let new_ask = bridge.ask("new", false).unwrap();
        assert!(wait_until(
            || bridge
                .current_jarvis_instance_id()
                .map(|jid| jid != old_child)
                .unwrap_or(false),
            Duration::from_secs(2)
        ));
        let new_child = bridge.current_jarvis_instance_id().unwrap();
        let _ = release_tx.send(());
        let response = task.await.unwrap();
        let body: Value = serde_json::from_str(&response_text(response).await).unwrap();
        assert_eq!(body["data"]["jarvisInstanceId"], old_child);
        assert_ne!(body["data"]["jarvisInstanceId"], new_child);
        *STATUS_REPLY_HOOK.lock().unwrap() = None;
        drop(new_ask);
        drop(keep);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hf01_cancel_response_identity_is_bound_to_operation_child() {
        let fake = GwFake::new(Arc::new(|request: &Value| {
            if request["op"] == "ask" && request["text"] == "keep" {
                Vec::new()
            } else {
                normal_behavior(request)
            }
        }));
        let (app, bridge) = test_app(&fake);
        let keep = bridge.ask("keep", false).unwrap();
        let turn = keep.id;
        assert!(fake.wait_ask("keep", Duration::from_secs(2)));
        let gateway_id = bridge.gateway_instance_id().to_string();
        let old_child = bridge.current_jarvis_instance_id().unwrap();
        let (ready_tx, mut ready_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        *CANCEL_REPORT_HOOK.lock().unwrap() = Some(Arc::new(move || {
            let _ = ready_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        }));
        let body_json = json!({
            "target": turn,
            "gatewayInstanceId": gateway_id,
            "jarvisInstanceId": old_child
        })
        .to_string();
        let app_for_task = app.clone();
        let task = tokio::spawn(async move {
            app_for_task
                .oneshot(http_request(
                    Method::POST,
                    "/v1/jarvis/cancel",
                    Some(&body_json),
                ))
                .await
                .unwrap()
        });
        ready_rx.recv().await.expect("cancel report hook reached");
        fake.close_stdout();
        assert!(wait_until(
            || bridge.current_jarvis_instance_id().is_none(),
            Duration::from_secs(2)
        ));
        let new_ask = bridge.ask("new", false).unwrap();
        assert!(wait_until(
            || bridge
                .current_jarvis_instance_id()
                .map(|jid| jid != old_child)
                .unwrap_or(false),
            Duration::from_secs(2)
        ));
        let new_child = bridge.current_jarvis_instance_id().unwrap();
        let _ = release_tx.send(());
        let response = task.await.unwrap();
        let body: Value = serde_json::from_str(&response_text(response).await).unwrap();
        assert_eq!(body["data"]["jarvisInstanceId"], old_child);
        assert_ne!(body["data"]["jarvisInstanceId"], new_child);
        assert_eq!(body["data"]["cleanup"]["outcome"], "written");
        *CANCEL_REPORT_HOOK.lock().unwrap() = None;
        drop(new_ask);
        drop(keep);
    }
}

#[cfg(test)]
mod remember_tests {
    use super::*;

    #[test]
    fn a_shared_exchange_fits_one_child_line() {
        for answer in ["ä".repeat(20_000), "\"\n".repeat(20_000), "kurz".to_string()] {
            let request = remember_request(&"ö".repeat(2000), &answer);
            assert!(request.to_string().len() <= CHILD_REMEMBER_BYTES);
            assert!(!request["answer"].as_str().unwrap().is_empty());
        }
    }
}
