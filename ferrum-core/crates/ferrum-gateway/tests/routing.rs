use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::Body,
    extract::State,
    http::{header, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use ferrum_gateway::{
    build_router,
    config::{Config, ProviderSpec, RoutingConfig, RoutingMode},
    providers::mock::MockBehavior,
    routing::{plan_route, ContentPolicy, HealthClass, ProviderClass, ProviderInfo},
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const CLOUD_MODEL: &str = "nvidia/routing-cloud-model";
const LOCAL_MODEL: &str = "ferrum-qwen:4b";
const FAKE_TEST_KEY: &str = "nvapi-routing-test-fake-key";

#[derive(Clone)]
struct CloudState {
    requests: Arc<Mutex<Vec<Value>>>,
    fail: bool,
    rate_limit_first: bool,
}

async fn cloud_handler(
    State(state): State<CloudState>,
    Json(body): Json<Value>,
) -> Response {
    let attempt = {
        let mut requests = state.requests.lock().unwrap();
        requests.push(body.clone());
        requests.len()
    };
    if state.rate_limit_first && attempt == 1 {
        let mut response = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error": {"message": "rate limit exceeded", "code": "rate_limit"}})),
        )
            .into_response();
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, "30".parse().unwrap());
        return response;
    }
    if state.fail {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": {"message": "cloud outage", "code": "internal"}})),
        )
            .into_response();
    }
    Json(json!({
        "id": "cloud-1",
        "object": "chat.completion",
        "model": body["model"],
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "cloud route ok"},
            "finish_reason": "stop"
        }]
    }))
    .into_response()
}

async fn spawn_cloud(fail: bool) -> (String, Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    spawn_cloud_mode(fail, false).await
}

async fn spawn_cloud_mode(
    fail: bool,
    rate_limit_first: bool,
) -> (String, Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/v1/chat/completions", post(cloud_handler))
        .with_state(CloudState {
            requests: requests.clone(),
            fail,
            rate_limit_first,
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{address}/v1"), requests, handle)
}

fn local_spec(behavior: MockBehavior) -> ProviderSpec {
    ProviderSpec::Mock {
        name: "local-mock".to_string(),
        model: LOCAL_MODEL.to_string(),
        behavior,
        delay: Duration::ZERO,
        timeout: None,
    }
}

fn cloud_spec(base_url: &str) -> ProviderSpec {
    ProviderSpec::NvidiaNim {
        name: "nvidia-cloud".to_string(),
        base_url: base_url.to_string(),
        model: CLOUD_MODEL.to_string(),
        api_key: Some(FAKE_TEST_KEY.to_string()),
        requires_key: true,
        timeout: Duration::from_millis(1000),
        enable_thinking: Some(false),
        max_tokens: Some(64),
    }
}

fn config_with(providers: Vec<ProviderSpec>, mode: RoutingMode, cloud_opt_in: bool) -> Config {
    let mut config = Config::for_test(
        "test-token",
        providers,
        16_384,
        Duration::from_millis(2000),
    );
    config.routing = RoutingConfig {
        mode,
        cloud_opt_in,
    };
    config
}

fn request_json(body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header(header::AUTHORIZATION, "Bearer test-token")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn body_with(model: Option<&str>, messages: Value, stream: bool) -> Value {
    body_with_consent(model, messages, stream, true)
}

fn body_with_consent(
    model: Option<&str>,
    messages: Value,
    stream: bool,
    allow_cloud_context: bool,
) -> Value {
    let mut body = json!({
        "messages": messages,
        "stream": stream,
        "allow_cloud_context": allow_cloud_context
    });
    if let Some(model) = model {
        body["model"] = json!(model);
    }
    body
}

fn simple_messages() -> Value {
    json!([{"role": "user", "content": "Hallo"}])
}

fn complex_messages() -> Value {
    json!([{
        "role": "user",
        "content": "Analysiere diesen Code und erstelle einen detaillierten Bericht zur Architektur."
    }])
}

async fn response_text(response: Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn provider(
    name: &str,
    model: &str,
    class: ProviderClass,
    configured: bool,
    health: HealthClass,
) -> ProviderInfo {
    ProviderInfo {
        name: name.to_string(),
        model: model.to_string(),
        class,
        configured,
        health,
    }
}

fn messages_from(prompt: &str) -> Vec<ferrum_gateway::types::Message> {
    vec![ferrum_gateway::types::Message {
        role: "user".to_string(),
        content: prompt.to_string(),
    }]
}

#[test]
fn local_mode_never_selects_cloud_even_for_complex_tasks() {
    let providers = vec![
        provider(
            "local",
            LOCAL_MODEL,
            ProviderClass::Local,
            true,
            HealthClass::Healthy,
        ),
        provider(
            "cloud",
            CLOUD_MODEL,
            ProviderClass::Cloud,
            true,
            HealthClass::Healthy,
        ),
    ];
    let messages = messages_from(
        "Analysiere diesen Code und erstelle einen detaillierten Bericht zur Architektur.",
    );
    let plan = plan_route(RoutingMode::Local, true, true, None, &messages, &providers);
    assert_eq!(plan.reason, "local_mode");
    assert_eq!(plan.candidate_names(), vec!["local"]);
    assert!(plan
        .candidates
        .iter()
        .all(|candidate| candidate.class == ProviderClass::Local));

    let plan = plan_route(
        RoutingMode::Local,
        true,
        true,
        Some(CLOUD_MODEL),
        &messages,
        &providers,
    );
    assert!(plan.candidates.is_empty());
    assert_eq!(plan.reason, "local_mode_cloud_model_blocked");
}

#[test]
fn hybrid_without_opt_in_never_selects_cloud() {
    let providers = vec![
        provider(
            "local",
            LOCAL_MODEL,
            ProviderClass::Local,
            true,
            HealthClass::Healthy,
        ),
        provider(
            "cloud",
            CLOUD_MODEL,
            ProviderClass::Cloud,
            true,
            HealthClass::Healthy,
        ),
    ];
    let messages = messages_from(
        "Analysiere diesen Code und erstelle einen detaillierten Bericht zur Architektur.",
    );
    let plan = plan_route(RoutingMode::Hybrid, false, true, None, &messages, &providers);
    assert_eq!(plan.reason, "hybrid_cloud_opt_in_required_local");
    assert_eq!(plan.candidate_names(), vec!["local"]);
}

#[test]
fn hybrid_complex_task_prefers_cloud_and_keeps_local_fallback() {
    let providers = vec![
        provider(
            "local",
            LOCAL_MODEL,
            ProviderClass::Local,
            true,
            HealthClass::Healthy,
        ),
        provider(
            "cloud",
            CLOUD_MODEL,
            ProviderClass::Cloud,
            true,
            HealthClass::Healthy,
        ),
    ];
    let messages = messages_from(
        "Analysiere diesen Code und erstelle einen detaillierten Bericht zur Architektur.",
    );
    let plan = plan_route(RoutingMode::Hybrid, true, true, None, &messages, &providers);
    assert_eq!(plan.reason, "hybrid_complex_task_cloud");
    assert_eq!(plan.candidate_names(), vec!["cloud", "local"]);
    assert!(plan.complex);
    assert_eq!(plan.content_policy, ContentPolicy::Normal);
}

#[test]
fn hybrid_considers_cloud_latency_and_availability() {
    let messages = messages_from(
        "Analysiere diesen Code und erstelle einen detaillierten Bericht zur Architektur.",
    );
    let slow_cloud = vec![
        provider(
            "local",
            LOCAL_MODEL,
            ProviderClass::Local,
            true,
            HealthClass::Healthy,
        ),
        provider(
            "cloud",
            CLOUD_MODEL,
            ProviderClass::Cloud,
            true,
            HealthClass::Slow,
        ),
    ];
    let plan = plan_route(RoutingMode::Hybrid, true, true, None, &messages, &slow_cloud);
    assert_eq!(plan.reason, "hybrid_cloud_slow_local");
    assert_eq!(plan.candidate_names(), vec!["local"]);

    let unavailable_cloud = vec![
        provider(
            "local",
            LOCAL_MODEL,
            ProviderClass::Local,
            true,
            HealthClass::Healthy,
        ),
        provider(
            "cloud",
            CLOUD_MODEL,
            ProviderClass::Cloud,
            false,
            HealthClass::Unavailable,
        ),
    ];
    let plan = plan_route(
        RoutingMode::Hybrid,
        true,
        true,
        None,
        &messages,
        &unavailable_cloud,
    );
    assert_eq!(plan.reason, "hybrid_cloud_unavailable_local");
    assert_eq!(plan.candidate_names(), vec!["local"]);
}

#[test]
fn sensitive_and_local_system_content_stay_local_in_every_mode() {
    let providers = vec![
        provider(
            "local",
            LOCAL_MODEL,
            ProviderClass::Local,
            true,
            HealthClass::Healthy,
        ),
        provider(
            "cloud",
            CLOUD_MODEL,
            ProviderClass::Cloud,
            true,
            HealthClass::Healthy,
        ),
    ];
    let sensitive = messages_from(
        "Analysiere meine Zugangsdaten mit Passwort und API-Key und erstelle einen Bericht.",
    );
    let plan = plan_route(
        RoutingMode::Hybrid,
        true,
        true,
        Some(CLOUD_MODEL),
        &sensitive,
        &providers,
    );
    assert_eq!(plan.content_policy, ContentPolicy::Sensitive);
    assert_eq!(plan.reason, "sensitive_content_local_only");
    assert_eq!(plan.candidate_names(), vec!["local"]);

    let local_system = messages_from(
        "Führe ein PowerShell-Kommando aus und zeige die GPU-Temperatur.",
    );
    let plan = plan_route(
        RoutingMode::Cloud,
        true,
        true,
        Some(CLOUD_MODEL),
        &local_system,
        &providers,
    );
    assert_eq!(plan.content_policy, ContentPolicy::LocalSystem);
    assert_eq!(plan.reason, "local_system_content_local_only");
    assert_eq!(plan.candidate_names(), vec!["local"]);

    let cloud_only = vec![provider(
        "cloud",
        CLOUD_MODEL,
        ProviderClass::Cloud,
        true,
        HealthClass::Healthy,
    )];
    let plan = plan_route(RoutingMode::Cloud, true, true, None, &sensitive, &cloud_only);
    assert!(plan.candidates.is_empty());
    assert_eq!(plan.reason, "sensitive_content_no_local_provider");
}

#[test]
fn config_rejects_hybrid_and_cloud_without_explicit_opt_in() {
    let hybrid = config_with(vec![local_spec(MockBehavior::Success)], RoutingMode::Hybrid, false);
    assert!(hybrid.validate().is_err());
    let cloud = config_with(vec![local_spec(MockBehavior::Success)], RoutingMode::Cloud, false);
    assert!(cloud.validate().is_err());
    assert!(build_router(hybrid).is_err());
    assert!(build_router(cloud).is_err());
}

#[test]
fn config_load_parses_routing_and_env_overrides() {
    let directory = tempfile::tempdir().unwrap();
    let token_env = "FERRUM_TEST_ROUTING_TOKEN_76B2";
    std::env::set_var(token_env, "test-token");
    let base = format!(
        r#"
[server]
bind = "127.0.0.1"
[auth]
token_env = "{token_env}"
[[providers]]
name = "mock"
kind = "mock"
model = "ferrum-mock-1"
"#
    );
    let missing_opt_in = directory.path().join("missing-opt-in.toml");
    std::fs::write(
        &missing_opt_in,
        format!("{base}\n[routing]\nmode = \"hybrid\"\n"),
    )
    .unwrap();
    assert!(Config::load(&missing_opt_in).is_err());

    let valid = directory.path().join("valid-routing.toml");
    std::fs::write(
        &valid,
        format!("{base}\n[routing]\nmode = \"hybrid\"\ncloud_opt_in = true\n"),
    )
    .unwrap();
    let config = Config::load(&valid).unwrap();
    assert_eq!(config.routing.mode, RoutingMode::Hybrid);
    assert!(config.routing.cloud_opt_in);

    std::env::set_var("FERRUM_ROUTING_MODE", "cloud");
    std::env::set_var("FERRUM_ROUTING_CLOUD_OPT_IN", "true");
    let overridden = Config::load(&valid).unwrap();
    assert_eq!(overridden.routing.mode, RoutingMode::Cloud);
    assert!(overridden.routing.cloud_opt_in);
    std::env::remove_var("FERRUM_ROUTING_MODE");
    std::env::remove_var("FERRUM_ROUTING_CLOUD_OPT_IN");
    std::env::remove_var(token_env);
}

#[tokio::test]
async fn hybrid_routes_complex_non_sensitive_to_cloud_and_preserves_context() {
    let (base, cloud_requests, handle) = spawn_cloud(false).await;
    let app = build_router(config_with(
        vec![cloud_spec(&base), local_spec(MockBehavior::Success)],
        RoutingMode::Hybrid,
        true,
    ))
    .unwrap();
    let messages = json!([
        {"role": "user", "content": "Merke dir: Projekt VORTEK."},
        {"role": "assistant", "content": "Notiert."},
        {"role": "user", "content": "Analysiere diesen Code und erstelle einen detaillierten Bericht zur Architektur."}
    ]);
    let response = app
        .oneshot(request_json(body_with(None, messages.clone(), false)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "nvidia-cloud");
    assert_eq!(response.headers()["x-ferrum-provider-class"], "cloud");
    assert_eq!(response.headers()["x-ferrum-routing-mode"], "hybrid");
    assert_eq!(
        response.headers()["x-ferrum-routing-reason"],
        "hybrid_complex_task_cloud"
    );
    assert_eq!(response.headers()["x-ferrum-model"], CLOUD_MODEL);
    let body: Value = serde_json::from_str(&response_text(response).await).unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "cloud route ok");
    assert_eq!(body["ferrum"]["mode"], "hybrid");
    assert_eq!(body["ferrum"]["provider"], "nvidia-cloud");
    assert_eq!(body["ferrum"]["provider_class"], "cloud");
    assert_eq!(body["ferrum"]["reason"], "hybrid_complex_task_cloud");
    assert_eq!(body["ferrum"]["model"], CLOUD_MODEL);
    assert_eq!(body["ferrum"]["complex"], true);

    let recorded = cloud_requests.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["model"], CLOUD_MODEL);
    assert_eq!(recorded[0]["messages"], messages);
    assert_eq!(recorded[0]["max_tokens"], 64);
    handle.abort();
}

#[tokio::test]
async fn hybrid_sensitive_content_and_system_commands_stay_local() {
    let (base, cloud_requests, handle) = spawn_cloud(false).await;
    let app = build_router(config_with(
        vec![cloud_spec(&base), local_spec(MockBehavior::Success)],
        RoutingMode::Hybrid,
        true,
    ))
    .unwrap();

    let sensitive = json!([{
        "role": "user",
        "content": "Analysiere meine Zugangsdaten mit Passwort und API-Key und erstelle einen Bericht."
    }]);
    let response = app
        .clone()
        .oneshot(request_json(body_with(
            Some(CLOUD_MODEL),
            sensitive,
            false,
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "local-mock");
    assert_eq!(
        response.headers()["x-ferrum-routing-reason"],
        "sensitive_content_local_only"
    );
    assert_eq!(cloud_requests.lock().unwrap().len(), 0);

    let system_command = json!([{
        "role": "user",
        "content": "Führe ein PowerShell-Kommando aus und zeige die GPU-Temperatur."
    }]);
    let response = app
        .oneshot(request_json(body_with(None, system_command, false)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "local-mock");
    assert_eq!(
        response.headers()["x-ferrum-routing-reason"],
        "local_system_content_local_only"
    );
    assert_eq!(cloud_requests.lock().unwrap().len(), 0);
    handle.abort();
}

#[tokio::test]
async fn hybrid_simple_task_uses_local_and_local_failure_never_reaches_cloud() {
    let (base, cloud_requests, handle) = spawn_cloud(false).await;
    let app = build_router(config_with(
        vec![local_spec(MockBehavior::Success), cloud_spec(&base)],
        RoutingMode::Hybrid,
        true,
    ))
    .unwrap();
    let response = app
        .oneshot(request_json(body_with(None, simple_messages(), false)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "local-mock");
    assert_eq!(
        response.headers()["x-ferrum-routing-reason"],
        "hybrid_simple_task_local"
    );
    assert_eq!(cloud_requests.lock().unwrap().len(), 0);
    handle.abort();

    let (base, cloud_requests, handle) = spawn_cloud(false).await;
    let app = build_router(config_with(
        vec![local_spec(MockBehavior::Error), cloud_spec(&base)],
        RoutingMode::Hybrid,
        true,
    ))
    .unwrap();
    let response = app
        .oneshot(request_json(body_with(None, simple_messages(), false)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = response_text(response).await;
    assert!(body.contains("all_providers_failed"));
    assert_eq!(cloud_requests.lock().unwrap().len(), 0);
    handle.abort();
}

#[tokio::test]
async fn hybrid_explicit_cloud_model_needs_opt_in_and_uses_cloud() {
    let (base, cloud_requests, handle) = spawn_cloud(false).await;
    let app = build_router(config_with(
        vec![local_spec(MockBehavior::Success), cloud_spec(&base)],
        RoutingMode::Hybrid,
        true,
    ))
    .unwrap();
    let response = app
        .oneshot(request_json(body_with(
            Some(CLOUD_MODEL),
            simple_messages(),
            false,
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "nvidia-cloud");
    assert_eq!(
        response.headers()["x-ferrum-routing-reason"],
        "hybrid_requested_model_cloud_opt_in"
    );
    assert_eq!(cloud_requests.lock().unwrap().len(), 1);
    handle.abort();
}

#[tokio::test]
async fn hybrid_cloud_failure_falls_back_to_local_not_to_local_failure_to_cloud() {
    let (base, cloud_requests, handle) = spawn_cloud(true).await;
    let app = build_router(config_with(
        vec![cloud_spec(&base), local_spec(MockBehavior::Success)],
        RoutingMode::Hybrid,
        true,
    ))
    .unwrap();
    let response = app
        .oneshot(request_json(body_with(None, complex_messages(), false)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(cloud_requests.lock().unwrap().len(), 1);
    assert_eq!(response.headers()["x-ferrum-provider"], "local-mock");
    assert_eq!(response.headers()["x-ferrum-provider-class"], "local");
    assert_eq!(
        response.headers()["x-ferrum-routing-reason"],
        "hybrid_complex_task_cloud"
    );
    handle.abort();
}

#[tokio::test]
async fn cloud_mode_uses_cloud_provider() {
    let (base, cloud_requests, handle) = spawn_cloud(false).await;
    let app = build_router(config_with(
        vec![local_spec(MockBehavior::Success), cloud_spec(&base)],
        RoutingMode::Cloud,
        true,
    ))
    .unwrap();
    let response = app
        .oneshot(request_json(body_with(None, simple_messages(), false)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "nvidia-cloud");
    assert_eq!(response.headers()["x-ferrum-provider-class"], "cloud");
    assert_eq!(response.headers()["x-ferrum-routing-mode"], "cloud");
    assert_eq!(response.headers()["x-ferrum-routing-reason"], "cloud_mode");
    assert_eq!(cloud_requests.lock().unwrap().len(), 1);
    handle.abort();
}

#[tokio::test]
async fn streaming_exposes_route_metadata_in_headers_and_chunks() {
    let app = build_router(config_with(
        vec![local_spec(MockBehavior::Success)],
        RoutingMode::Hybrid,
        true,
    ))
    .unwrap();
    let response = app
        .oneshot(request_json(body_with(None, simple_messages(), true)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-routing-mode"], "hybrid");
    assert_eq!(
        response.headers()["x-ferrum-routing-reason"],
        "hybrid_simple_task_local"
    );
    let body = response_text(response).await;
    assert!(body.contains("\"provider\":\"local-mock\""));
    assert!(body.contains("\"provider_class\":\"local\""));
    assert!(body.contains("\"reason\":\"hybrid_simple_task_local\""));
    assert!(body.contains("[DONE]"));
}

#[tokio::test]
async fn routing_quota_limit_rejects_before_cloud_call() {
    let directory = tempfile::tempdir().unwrap();
    let (base, cloud_requests, handle) = spawn_cloud(false).await;
    let mut config = config_with(
        vec![local_spec(MockBehavior::Success), cloud_spec(&base)],
        RoutingMode::Hybrid,
        true,
    );
    config.usage_file = Some(directory.path().join("usage.json"));
    config.daily_request_limit = 1;
    let app = build_router(config).unwrap();
    let first = app
        .clone()
        .oneshot(request_json(body_with(None, complex_messages(), false)))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let second = app
        .oneshot(request_json(body_with(None, complex_messages(), false)))
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(response_text(second).await.contains("daily_limit_exceeded"));
    assert_eq!(cloud_requests.lock().unwrap().len(), 1);
    handle.abort();
}

#[test]
fn unknown_health_is_fail_closed_and_failed_cloud_prefers_local() {
    assert_eq!(
        HealthClass::from_snapshot(true, "healthy", false),
        HealthClass::Healthy
    );
    assert_eq!(
        HealthClass::from_snapshot(true, "starting", false),
        HealthClass::Unavailable
    );
    assert_eq!(
        HealthClass::from_snapshot(true, "unknown", false),
        HealthClass::Unavailable
    );
    let providers = vec![
        provider(
            "local",
            LOCAL_MODEL,
            ProviderClass::Local,
            true,
            HealthClass::Healthy,
        ),
        provider(
            "cloud",
            CLOUD_MODEL,
            ProviderClass::Cloud,
            true,
            HealthClass::Failed,
        ),
    ];
    let messages = messages_from(
        "Analysiere diesen Code und erstelle einen detaillierten Bericht zur Architektur.",
    );
    let plan = plan_route(RoutingMode::Hybrid, true, true, None, &messages, &providers);
    assert_eq!(plan.reason, "hybrid_cloud_unavailable_local");
    assert_eq!(plan.candidate_names(), vec!["local"]);
}

#[test]
fn unclassified_requests_are_fail_closed_local_only() {
    let providers = vec![
        provider(
            "local",
            LOCAL_MODEL,
            ProviderClass::Local,
            true,
            HealthClass::Healthy,
        ),
        provider(
            "cloud",
            CLOUD_MODEL,
            ProviderClass::Cloud,
            true,
            HealthClass::Healthy,
        ),
    ];
    let complex = "Analysiere diesen Code und erstelle einen detaillierten Bericht zur Architektur.";
    let variants = vec![
        vec![ferrum_gateway::types::Message {
            role: "tool".to_string(),
            content: complex.to_string(),
        }],
        vec![ferrum_gateway::types::Message {
            role: "user".to_string(),
            content: "   ".to_string(),
        }],
        vec![ferrum_gateway::types::Message {
            role: "system".to_string(),
            content: complex.to_string(),
        }],
        vec![ferrum_gateway::types::Message {
            role: "user".to_string(),
            content: complex.to_string(),
        }, ferrum_gateway::types::Message {
            role: "assistant".to_string(),
            content: "".to_string(),
        }],
    ];
    for messages in variants {
        let plan = plan_route(
            RoutingMode::Hybrid,
            true,
            true,
            Some(CLOUD_MODEL),
            &messages,
            &providers,
        );
        assert_eq!(plan.content_policy, ContentPolicy::Unclassified);
        assert_eq!(plan.reason, "unclassified_content_local_only");
        assert_eq!(plan.candidate_names(), vec!["local"]);
    }

    let cloud_only = vec![provider(
        "cloud",
        CLOUD_MODEL,
        ProviderClass::Cloud,
        true,
        HealthClass::Healthy,
    )];
    let plan = plan_route(
        RoutingMode::Cloud,
        true,
        true,
        Some(CLOUD_MODEL),
        &messages_from(complex),
        &providers[1..],
    );
    assert_eq!(plan.content_policy, ContentPolicy::Normal);
    let plan = plan_route(
        RoutingMode::Cloud,
        true,
        true,
        None,
        &[ferrum_gateway::types::Message {
            role: "developer".to_string(),
            content: complex.to_string(),
        }],
        &cloud_only,
    );
    assert_eq!(plan.content_policy, ContentPolicy::Unclassified);
    assert_eq!(plan.reason, "unclassified_content_no_local_provider");
    assert!(plan.candidates.is_empty());
}

#[test]
fn expanded_personal_and_confidential_markers_stay_local() {
    let providers = vec![
        provider(
            "local",
            LOCAL_MODEL,
            ProviderClass::Local,
            true,
            HealthClass::Healthy,
        ),
        provider(
            "cloud",
            CLOUD_MODEL,
            ProviderClass::Cloud,
            true,
            HealthClass::Healthy,
        ),
    ];
    for prompt in [
        "Analysiere meine Wohnadresse, E-Mail und Telefonnummer und erstelle einen Bericht.",
        "Prüfe meine Bankverbindung und Kontonummer und erkläre den Vertrag im Detail.",
        "Fasse meinen Befund und die Medikamente für die Therapie zusammen.",
        "Analysiere den Lebenslauf und die Bewerbung für diese Position.",
    ] {
        let plan = plan_route(
            RoutingMode::Hybrid,
            true,
            true,
            Some(CLOUD_MODEL),
            &messages_from(prompt),
            &providers,
        );
        assert_eq!(plan.content_policy, ContentPolicy::Sensitive, "{prompt}");
        assert_eq!(plan.reason, "sensitive_content_local_only");
        assert_eq!(plan.candidate_names(), vec!["local"]);
    }
}

#[tokio::test]
async fn hybrid_429_rate_limit_cools_cloud_down_and_next_request_uses_local() {
    let (base, cloud_requests, handle) = spawn_cloud_mode(false, true).await;
    let app = build_router(config_with(
        vec![cloud_spec(&base), local_spec(MockBehavior::Success)],
        RoutingMode::Hybrid,
        true,
    ))
    .unwrap();

    let first = app
        .clone()
        .oneshot(request_json(body_with(None, complex_messages(), false)))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(first.headers()["x-ferrum-provider"], "local-mock");
    assert_eq!(first.headers()["x-ferrum-provider-class"], "local");
    assert_eq!(first.headers()["x-ferrum-model"], LOCAL_MODEL);
    assert_eq!(
        first.headers()["x-ferrum-routing-reason"],
        "hybrid_complex_task_cloud"
    );
    assert_eq!(cloud_requests.lock().unwrap().len(), 1);

    let second = app
        .oneshot(request_json(body_with(None, complex_messages(), false)))
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(second.headers()["x-ferrum-provider"], "local-mock");
    assert_eq!(
        second.headers()["x-ferrum-routing-reason"],
        "hybrid_cloud_unavailable_local"
    );
    let body: Value = serde_json::from_str(&response_text(second).await).unwrap();
    assert_eq!(body["ferrum"]["reason"], "hybrid_cloud_unavailable_local");
    assert_eq!(body["ferrum"]["provider_class"], "local");
    assert_eq!(body["ferrum"]["model"], LOCAL_MODEL);
    assert_eq!(cloud_requests.lock().unwrap().len(), 1);
    handle.abort();
}

#[tokio::test]
async fn unclassified_gateway_request_never_reaches_cloud() {
    let (base, cloud_requests, handle) = spawn_cloud(false).await;
    let app = build_router(config_with(
        vec![cloud_spec(&base), local_spec(MockBehavior::Success)],
        RoutingMode::Hybrid,
        true,
    ))
    .unwrap();
    let messages = json!([{
        "role": "tool",
        "content": "Analysiere diesen Code und erstelle einen detaillierten Bericht zur Architektur."
    }]);
    let response = app
        .oneshot(request_json(body_with(None, messages, false)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "local-mock");
    assert_eq!(
        response.headers()["x-ferrum-routing-reason"],
        "unclassified_content_local_only"
    );
    let body: Value = serde_json::from_str(&response_text(response).await).unwrap();
    assert_eq!(body["ferrum"]["content_policy"], "unclassified");
    assert_eq!(cloud_requests.lock().unwrap().len(), 0);
    handle.abort();
}

#[tokio::test]
async fn models_endpoint_exposes_provider_class_and_routing_mode() {
    let (base, _cloud_requests, handle) = spawn_cloud(false).await;
    let app = build_router(config_with(
        vec![local_spec(MockBehavior::Success), cloud_spec(&base)],
        RoutingMode::Hybrid,
        true,
    ))
    .unwrap();
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/models")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&response_text(response).await).unwrap();
    assert_eq!(body["routing"]["mode"], "hybrid");
    assert_eq!(body["routing"]["cloud_opt_in"], true);
    let classes: Vec<&str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["provider_class"].as_str().unwrap())
        .collect();
    assert_eq!(classes, vec!["local", "cloud"]);
    handle.abort();
}

#[test]
fn context_sharing_consent_is_required_for_cloud_in_plan_route() {
    let providers = vec![
        provider(
            "local",
            LOCAL_MODEL,
            ProviderClass::Local,
            true,
            HealthClass::Healthy,
        ),
        provider(
            "cloud",
            CLOUD_MODEL,
            ProviderClass::Cloud,
            true,
            HealthClass::Healthy,
        ),
    ];
    let complex = messages_from(
        "Analysiere diesen Code und erstelle einen detaillierten Bericht zur Architektur.",
    );

    // HYBRID with mode opt-in but without data sharing consent stays local.
    let plan = plan_route(RoutingMode::Hybrid, true, false, None, &complex, &providers);
    assert_eq!(plan.reason, "hybrid_context_sharing_required_local");
    assert_eq!(plan.candidate_names(), vec!["local"]);
    assert_eq!(plan.content_policy, ContentPolicy::Normal);

    // Explicit cloud model request without consent stays local too.
    let plan = plan_route(
        RoutingMode::Hybrid,
        true,
        false,
        Some(CLOUD_MODEL),
        &complex,
        &providers,
    );
    assert_eq!(plan.reason, "hybrid_context_sharing_required_local");
    assert_eq!(plan.candidate_names(), vec!["local"]);

    // CLOUD without consent is blocked when cloud is the only provider.
    let cloud_only = vec![providers[1].clone()];
    let plan = plan_route(RoutingMode::Cloud, true, false, None, &complex, &cloud_only);
    assert_eq!(plan.reason, "cloud_context_sharing_required");
    assert!(plan.candidates.is_empty());
    let plan = plan_route(RoutingMode::Cloud, true, false, None, &complex, &providers);
    assert_eq!(plan.reason, "cloud_context_sharing_required");
    assert!(plan.candidates.is_empty());

    // Mode opt-in alone is never enough, but mode opt-in plus consent works.
    let plan = plan_route(RoutingMode::Cloud, false, true, None, &complex, &providers);
    assert_eq!(plan.reason, "cloud_opt_in_required");
    assert!(plan.candidates.is_empty());
    let plan = plan_route(RoutingMode::Cloud, true, true, None, &complex, &providers);
    assert_eq!(plan.reason, "cloud_mode");
    assert_eq!(plan.candidate_names(), vec!["cloud"]);

    // Consented sensitive content still stays local (defense in depth).
    let sensitive = messages_from(
        "Analysiere meine Zugangsdaten mit Passwort und API-Key und erstelle einen Bericht.",
    );
    let plan = plan_route(RoutingMode::Hybrid, true, true, None, &sensitive, &providers);
    assert_eq!(plan.reason, "sensitive_content_local_only");
    assert_eq!(plan.candidate_names(), vec!["local"]);
}

#[tokio::test]
async fn hybrid_without_context_consent_keeps_request_local_and_never_calls_cloud() {
    let (base, cloud_requests, handle) = spawn_cloud(false).await;
    let app = build_router(config_with(
        vec![cloud_spec(&base), local_spec(MockBehavior::Success)],
        RoutingMode::Hybrid,
        true,
    ))
    .unwrap();
    let response = app
        .oneshot(request_json(body_with_consent(
            None,
            complex_messages(),
            false,
            false,
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "local-mock");
    assert_eq!(response.headers()["x-ferrum-provider-class"], "local");
    assert_eq!(
        response.headers()["x-ferrum-routing-reason"],
        "hybrid_context_sharing_required_local"
    );
    assert_eq!(cloud_requests.lock().unwrap().len(), 0);
    handle.abort();
}

#[tokio::test]
async fn cloud_without_context_consent_is_blocked_and_never_calls_cloud() {
    let (base, cloud_requests, handle) = spawn_cloud(false).await;
    let app = build_router(config_with(
        vec![local_spec(MockBehavior::Success), cloud_spec(&base)],
        RoutingMode::Cloud,
        true,
    ))
    .unwrap();
    let response = app
        .oneshot(request_json(body_with_consent(
            None,
            complex_messages(),
            false,
            false,
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response.headers()["x-ferrum-routing-reason"],
        "cloud_context_sharing_required"
    );
    let body = response_text(response).await;
    assert!(body.contains("cloud_context_sharing_required"));
    assert_eq!(cloud_requests.lock().unwrap().len(), 0);
    handle.abort();
}

#[tokio::test]
async fn status_endpoint_exposes_providers_rate_limits_and_last_route() {
    let (base, _cloud_requests, handle) = spawn_cloud(false).await;
    let app = build_router(config_with(
        vec![local_spec(MockBehavior::Success), cloud_spec(&base)],
        RoutingMode::Hybrid,
        true,
    ))
    .unwrap();

    let unauthorized = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

    let chat = app
        .clone()
        .oneshot(request_json(body_with(None, complex_messages(), false)))
        .await
        .unwrap();
    assert_eq!(chat.status(), StatusCode::OK);

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/status")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&response_text(response).await).unwrap();
    assert_eq!(body["read_only"], true);
    assert_eq!(body["routing"]["mode"], "hybrid");
    assert_eq!(body["routing"]["cloud_opt_in"], true);
    assert_eq!(body["routing"]["cloud_context_sharing"], "required_per_request");
    assert_eq!(body["routing"]["cloud_context_field"], "allow_cloud_context");
    assert_eq!(body["routing"]["default_model"], LOCAL_MODEL);

    let providers = body["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 2);
    let local = providers
        .iter()
        .find(|item| item["name"] == "local-mock")
        .unwrap();
    assert_eq!(local["provider_class"], "local");
    assert_eq!(local["configured"], true);
    assert_eq!(local["key_required"], false);
    assert_eq!(local["connection"], "healthy");
    assert_eq!(local["cooling_down"], false);
    assert!(local["timeout_hint_ms"].is_u64());
    let cloud = providers
        .iter()
        .find(|item| item["name"] == "nvidia-cloud")
        .unwrap();
    assert_eq!(cloud["provider_class"], "cloud");
    assert_eq!(cloud["model"], CLOUD_MODEL);
    assert_eq!(cloud["key_required"], true);
    assert_eq!(cloud["key_present"], true);
    assert_eq!(cloud["configured"], true);
    assert_eq!(cloud["connection"], "healthy");

    let rate_limits = &body["rate_limits"];
    assert!(rate_limits["date"].is_string());
    assert!(rate_limits["daily_request_limit"].is_u64());
    assert!(rate_limits["daily_token_limit"].is_u64());
    assert!(rate_limits["requests_today"].as_u64().unwrap() >= 1);
    assert_eq!(rate_limits["quota_retry_after_seconds"], 60);
    assert!(rate_limits["models"].is_object());

    let last_route = &body["last_route"];
    assert_eq!(last_route["outcome"], "ok");
    assert_eq!(last_route["mode"], "hybrid");
    assert_eq!(last_route["provider"], "nvidia-cloud");
    assert_eq!(last_route["provider_class"], "cloud");
    assert_eq!(last_route["model"], CLOUD_MODEL);
    assert_eq!(last_route["reason"], "hybrid_complex_task_cloud");

    let text = body.to_string();
    assert!(!text.contains("test-token"));
    assert!(!text.contains("nvapi-"));
    assert!(!text.contains("Analysiere diesen Code"));
    handle.abort();
}
