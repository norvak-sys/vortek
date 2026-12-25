use std::time::Duration;

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
};
use ferrum_gateway::{
    build_router,
    config::{Config, ProviderSpec},
    provider::Provider,
    providers::mock::{MockBehavior, MockProvider},
    types::{ChatRequest, Message},
};
use http_body_util::BodyExt;
use tower::ServiceExt;

fn mock(name: &str, behavior: MockBehavior, delay_ms: u64) -> ProviderSpec {
    ProviderSpec::Mock {
        name: name.to_string(),
        model: "ferrum-mock-1".to_string(),
        behavior,
        delay: Duration::from_millis(delay_ms),
        timeout: None,
    }
}

fn test_config(providers: Vec<ProviderSpec>, max: usize, timeout_ms: u64) -> Config {
    Config::for_test(
        "test-token",
        providers,
        max,
        Duration::from_millis(timeout_ms),
    )
}

fn post(body: &str, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

fn health(token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().method("GET").uri("/health");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(Body::empty()).unwrap()
}

async fn text(response: axum::response::Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[test]
fn config_rejects_non_loopback_bind() {
    let mut config = test_config(vec![mock("mock", MockBehavior::Success, 0)], 1024, 100);
    config.bind = "0.0.0.0".to_string();
    assert!(config.validate().is_err());
}

#[test]
fn config_requires_token() {
    let mut config = test_config(vec![mock("mock", MockBehavior::Success, 0)], 1024, 100);
    config.token.clear();
    assert!(config.validate().is_err());
}

#[test]
fn config_requires_a_provider() {
    let config = test_config(Vec::new(), 1024, 100);
    assert!(config.validate().is_err());
}

#[tokio::test]
async fn missing_token_returns_401_json() {
    let app = build_router(test_config(
        vec![mock("mock", MockBehavior::Success, 0)],
        1024,
        100,
    ))
    .unwrap();
    let response = app
        .oneshot(post(
            r#"{"model":"ferrum-mock-1","messages":[{"role":"user","content":"Hallo"}]}"#,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/json"
    );
    let body = text(response).await;
    assert!(body.contains("\"code\":\"invalid_api_key\""));
}

#[tokio::test]
async fn wrong_token_returns_401_json() {
    let app = build_router(test_config(
        vec![mock("mock", MockBehavior::Success, 0)],
        1024,
        100,
    ))
    .unwrap();
    let response = app
        .oneshot(post(
            r#"{"model":"ferrum-mock-1","messages":[{"role":"user","content":"Hallo"}]}"#,
            Some("wrong-token"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = text(response).await;
    assert!(body.contains("\"code\":\"invalid_api_key\""));
}

#[tokio::test]
async fn valid_token_returns_completion() {
    let app = build_router(test_config(
        vec![mock("mock", MockBehavior::Success, 0)],
        1024,
        100,
    ))
    .unwrap();
    let response = app
        .oneshot(post(
            r#"{"model":"ferrum-mock-1","messages":[{"role":"user","content":"Hallo"}]}"#,
            Some("test-token"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "mock");
    let body = text(response).await;
    assert!(body.contains("\"object\":\"chat.completion\""));
    assert!(body.contains("FERRUM mock: Hallo"));
}

#[tokio::test]
async fn request_too_large_returns_413_json() {
    let app = build_router(test_config(
        vec![mock("mock", MockBehavior::Success, 0)],
        64,
        100,
    ))
    .unwrap();
    let body = format!(
        r#"{{"model":"ferrum-mock-1","messages":[{{"role":"user","content":"{}"}}]}}"#,
        "x".repeat(200)
    );
    let response = app
        .oneshot(post(&body, Some("test-token")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = text(response).await;
    assert!(body.contains("\"code\":\"request_too_large\""));
}

#[tokio::test]
async fn timeout_falls_back_to_next_provider() {
    let app = build_router(test_config(
        vec![
            mock("slow", MockBehavior::Timeout, 200),
            mock("fast", MockBehavior::Success, 0),
        ],
        1024,
        30,
    ))
    .unwrap();
    let response = app
        .oneshot(post(
            r#"{"model":"ferrum-mock-1","messages":[{"role":"user","content":"Hallo"}]}"#,
            Some("test-token"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "fast");
}

#[tokio::test]
async fn error_falls_back_to_next_provider() {
    let app = build_router(test_config(
        vec![
            mock("broken", MockBehavior::Error, 0),
            mock("working", MockBehavior::Success, 0),
        ],
        1024,
        100,
    ))
    .unwrap();
    let response = app
        .oneshot(post(
            r#"{"model":"ferrum-mock-1","messages":[{"role":"user","content":"Hallo"}]}"#,
            Some("test-token"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "working");
}

#[tokio::test]
async fn all_providers_fail_returns_502() {
    let app = build_router(test_config(
        vec![
            mock("broken-a", MockBehavior::Error, 0),
            mock("broken-b", MockBehavior::Error, 0),
        ],
        1024,
        100,
    ))
    .unwrap();
    let response = app
        .oneshot(post(
            r#"{"model":"ferrum-mock-1","messages":[{"role":"user","content":"Hallo"}]}"#,
            Some("test-token"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = text(response).await;
    assert!(body.contains("\"code\":\"all_providers_failed\""));
}

#[tokio::test]
async fn streaming_events_are_in_order() {
    let app = build_router(test_config(
        vec![mock("mock", MockBehavior::Success, 0)],
        1024,
        100,
    ))
    .unwrap();
    let response = app
        .oneshot(post(
            r#"{"model":"ferrum-mock-1","messages":[{"role":"user","content":"Hallo"}],"stream":true}"#,
            Some("test-token"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    let body = text(response).await;
    let role = body.find("\"role\":\"assistant\"").unwrap();
    let first_content = body.find("FERRUM").unwrap();
    let finish = body.find("\"finish_reason\":\"stop\"").unwrap();
    let done = body.find("[DONE]").unwrap();
    assert!(role < first_content);
    assert!(first_content < finish);
    assert!(finish < done);
}

#[tokio::test]
async fn health_requires_token() {
    let app = build_router(test_config(
        vec![mock("mock", MockBehavior::Success, 0)],
        1024,
        100,
    ))
    .unwrap();
    let response = app.clone().oneshot(health(None)).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = app.oneshot(health(Some("test-token"))).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn cors_preflight_allows_only_the_ui_origin() {
    let app = build_router(test_config(
        vec![mock("mock", MockBehavior::Success, 0)],
        1024,
        100,
    ))
    .unwrap();
    let allowed = Request::builder()
        .method("OPTIONS")
        .uri("/v1/chat/completions")
        .header(header::ORIGIN, "http://127.0.0.1:3000")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
        .header(
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            "authorization,content-type",
        )
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(allowed).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "http://127.0.0.1:3000"
    );

    let denied = Request::builder()
        .method("OPTIONS")
        .uri("/v1/chat/completions")
        .header(header::ORIGIN, "http://evil.example")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(denied).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(response
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());
}

#[tokio::test]
async fn model_routing_uses_only_matching_provider() {
    let app = build_router(test_config(
        vec![
            mock("normal", MockBehavior::Success, 0),
            ProviderSpec::Mock {
                name: "timeout-only".to_string(),
                model: "ferrum-timeout-1".to_string(),
                behavior: MockBehavior::Timeout,
                delay: Duration::from_millis(500),
                timeout: Some(Duration::from_millis(20)),
            },
        ],
        1024,
        1000,
    ))
    .unwrap();
    let response = app
        .oneshot(post(
            r#"{"model":"ferrum-timeout-1","messages":[{"role":"user","content":"Hallo"}]}"#,
            Some("test-token"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = text(response).await;
    assert!(body.contains("timed out after 20 ms"));
}

#[tokio::test]
async fn mock_is_deterministic() {
    let provider = MockProvider::new(
        "mock".to_string(),
        "ferrum-mock-1".to_string(),
        MockBehavior::Success,
        Duration::ZERO,
    );
    let request = ChatRequest {
        model: Some("ferrum-mock-1".to_string()),
        messages: vec![Message {
            role: "user".to_string(),
            content: "Hallo".to_string(),
        }],
        stream: None,
        temperature: None,
        allow_cloud_context: false,
    };
    let first = provider.complete(&request).await.unwrap();
    let second = provider.complete(&request).await.unwrap();
    assert_eq!(first.content, second.content);
    assert_eq!(first.model, second.model);
}

#[tokio::test]
async fn audit_log_has_metadata_but_no_payload() {
    let directory = tempfile::tempdir().unwrap();
    let audit_path = directory.path().join("audit.jsonl");
    let mut config = test_config(
        vec![mock("mock", MockBehavior::Success, 0)],
        1024,
        100,
    );
    config.audit_log = Some(audit_path.clone());
    let app = build_router(config).unwrap();
    let secret = "super-secret-prompt-123";
    let body = format!(
        r#"{{"model":"ferrum-mock-1","messages":[{{"role":"user","content":"{secret}"}}]}}"#
    );
    let response = app
        .oneshot(post(&body, Some("test-token")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let logged = std::fs::read_to_string(audit_path).unwrap();
    assert!(logged.contains("\"provider\":\"mock\""));
    assert!(logged.contains("\"result\":\"ok\""));
    assert!(!logged.contains(secret));
    assert!(!logged.contains("test-token"));
}
