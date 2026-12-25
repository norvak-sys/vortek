use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{header, HeaderMap, HeaderName, HeaderValue, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use ferrum_gateway::{
    build_router,
    config::{Config, ProviderSpec, RoutingConfig, RoutingMode},
    error::ProviderError,
    keys::{FileKeyStore, KeyStore},
    providers::mock::MockBehavior,
    types::{ChatRequest, Message},
};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tower::ServiceExt;

const MODEL: &str = "nvidia/test-model";
const KEY: &str = "nvapi-unit-test-key-1234";

fn nvidia_spec_named(
    name: &str,
    base_url: &str,
    api_key: Option<&str>,
    timeout_ms: u64,
    model: &str,
) -> ProviderSpec {
    ProviderSpec::NvidiaNim {
        name: name.to_string(),
        base_url: base_url.to_string(),
        model: model.to_string(),
        api_key: api_key.map(str::to_string),
        requires_key: true,
        timeout: Duration::from_millis(timeout_ms),
        enable_thinking: None,
        max_tokens: None,
    }
}

fn nvidia_spec(base_url: &str, api_key: Option<&str>, timeout_ms: u64, model: &str) -> ProviderSpec {
    nvidia_spec_named("nvidia-nim", base_url, api_key, timeout_ms, model)
}

fn local_ollama_spec(base_url: &str, model: &str) -> ProviderSpec {
    ProviderSpec::OpenAiCompatible {
        name: "local-ollama".to_string(),
        base_url: base_url.to_string(),
        model: model.to_string(),
        api_key: None,
        requires_key: false,
        timeout: Duration::from_millis(1000),
    }
}

fn mock_spec(name: &str, model: &str, behavior: MockBehavior) -> ProviderSpec {
    ProviderSpec::Mock {
        name: name.to_string(),
        model: model.to_string(),
        behavior,
        delay: Duration::ZERO,
        timeout: None,
    }
}

fn test_config(providers: Vec<ProviderSpec>) -> Config {
    let has_nvidia = providers
        .iter()
        .any(|provider| matches!(provider, ProviderSpec::NvidiaNim { .. }));
    let has_local = providers
        .iter()
        .any(|provider| !matches!(provider, ProviderSpec::NvidiaNim { .. }));
    let mut config = Config::for_test(
        "test-token",
        providers,
        8192,
        Duration::from_millis(1000),
    );
    if has_nvidia {
        config.routing = RoutingConfig {
            mode: if has_local {
                RoutingMode::Hybrid
            } else {
                RoutingMode::Cloud
            },
            cloud_opt_in: true,
        };
    }
    config
}

fn chat_request(stream: bool, temperature: Option<f32>) -> ChatRequest {
    ChatRequest {
        model: Some(MODEL.to_string()),
        messages: vec![Message {
            role: "user".to_string(),
            content: "Hallo NVIDIA".to_string(),
        }],
        stream: Some(stream),
        temperature,
        allow_cloud_context: true,
    }
}

fn chat_body(model: &str, stream: bool, temperature: Option<f32>) -> String {
    let mut body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "Hallo"}],
        "stream": stream,
        "allow_cloud_context": true,
    });
    if let Some(temperature) = temperature {
        body["temperature"] = json!(temperature);
    }
    body.to_string()
}

fn gateway_post(body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header(header::AUTHORIZATION, "Bearer test-token")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn response_text(response: Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

async fn spawn_mock(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{address}/v1"), handle)
}

async fn spawn_reply(
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: String,
    delay_ms: u64,
) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/v1/chat/completions", post(static_reply_handler))
        .with_state(StaticReply {
            status,
            headers,
            body,
            delay_ms,
        });
    spawn_mock(app).await
}

#[derive(Clone)]
struct RecordingState {
    requests: Arc<Mutex<Vec<(String, Value)>>>,
}

#[derive(Clone)]
struct StaticReply {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: String,
    delay_ms: u64,
}

async fn recording_complete_handler(
    State(state): State<RecordingState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    state
        .requests
        .lock()
        .unwrap()
        .push((authorization, body));
    Json(json!({
        "id": "id-123",
        "object": "chat.completion",
        "model": MODEL,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "NVIDIA NIM says hello"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 9, "completion_tokens": 4, "total_tokens": 13}
    }))
    .into_response()
}

async fn static_reply_handler(State(state): State<StaticReply>) -> Response {
    if state.delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(state.delay_ms)).await;
    }
    let mut response = (state.status, state.body.clone()).into_response();
    for (name, value) in &state.headers {
        response.headers_mut().insert(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    response
}

async fn sse_handler() -> Response {
    let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
        Ok(Bytes::from(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\r\n\r\n",
        )),
        Ok(Bytes::from(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hidden\"}}]}\n\n",
        )),
        Ok(Bytes::from(
            "data: {\"choices\":[{\"delta\":{\"content\":\"NVIDIA \"}}]}\n\n",
        )),
        Ok(Bytes::from(
            "data: {\"choices\":[{\"delta\":{\"content\":\"NIM ok\"}}]}\n\n",
        )),
        Ok(Bytes::from("data: [DONE]\n\n")),
    ];
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(futures_util::stream::iter(chunks)))
        .unwrap()
}

struct DropSignal {
    sender: Option<oneshot::Sender<()>>,
}

impl Drop for DropSignal {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(());
        }
    }
}

#[derive(Clone)]
struct CancelState {
    dropped: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

async fn cancel_handler(State(state): State<CancelState>) -> Response {
    let sender = state.dropped.lock().unwrap().take();
    let stream = async_stream::stream! {
        let _guard = DropSignal { sender };
        let mut ticker = tokio::time::interval(Duration::from_millis(15));
        let mut count = 0u32;
        loop {
            ticker.tick().await;
            count += 1;
            yield Ok::<Bytes, std::io::Error>(Bytes::from(format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"chunk-{count}\"}}}}]}}\n\n"
            )));
            if count >= 200 {
                break;
            }
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

async fn slow_stream_handler() -> Response {
    let stream = async_stream::stream! {
        yield Ok::<Bytes, std::io::Error>(Bytes::from(
            "data: {\"choices\":[{\"delta\":{\"content\":\"NVIDIA start\"}}]}\n\n",
        ));
        futures_util::future::pending::<()>().await;
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

#[derive(Clone)]
struct LocalOllamaState {
    requests: Arc<Mutex<Vec<(String, String, Value)>>>,
}

async fn local_ollama_handler(
    State(state): State<LocalOllamaState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let stream = body["stream"].as_bool().unwrap_or(false);
    state.requests.lock().unwrap().push((
        authorization,
        "/v1/chat/completions".to_string(),
        body.clone(),
    ));
    if stream {
        let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
            Ok(Bytes::from(
                "data: {\"choices\":[{\"delta\":{\"content\":\"local \"}}]}\n\n",
            )),
            Ok(Bytes::from(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ollama ok\"}}]}\n\n",
            )),
            Ok(Bytes::from("data: [DONE]\n\n")),
        ];
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from_stream(futures_util::stream::iter(chunks)))
            .unwrap()
    } else {
        Json(json!({
            "id": "ollama-1",
            "object": "chat.completion",
            "model": body["model"],
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "local ollama ok"},
                "finish_reason": "stop"
            }]
        }))
        .into_response()
    }
}

#[test]
fn example_config_keeps_nvidia_provider_disabled_by_default() {
    let example = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/ferrum-gateway.example.toml"
    ))
    .unwrap();
    let active_kinds: Vec<&str> = example
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#') && line.starts_with("kind ="))
        .collect();
    assert!(!active_kinds.is_empty());
    assert!(active_kinds
        .iter()
        .all(|line| *line == "kind = \"mock\""));
    assert!(example.contains("# kind = \"nvidia_nim\""));
    assert!(example.contains("# base_url = \"https://integrate.api.nvidia.com/v1\""));

    let opt_in = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/ferrum-gateway.nvidia.example.toml"
    ))
    .unwrap();
    let opt_in_kinds: Vec<&str> = opt_in
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#') && line.starts_with("kind ="))
        .collect();
    assert_eq!(opt_in_kinds, vec!["kind = \"nvidia_nim\""]);
    assert!(opt_in.contains("model = \"nvidia/nemotron-3.5-lightning-30b-a3b\""));
    assert!(opt_in.contains("enable_thinking = false"));
    assert!(opt_in.contains("max_tokens = 128"));
    assert!(opt_in.contains("[routing]"));
    assert!(opt_in.contains("mode = \"cloud\""));
    assert!(opt_in.contains("cloud_opt_in = true"));
    assert!(!opt_in.contains("nvapi-"));
    assert!(!opt_in.contains("API_KEY ="));

    let hybrid = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/ferrum-gateway.hybrid.example.toml"
    ))
    .unwrap();
    assert!(hybrid.contains("mode = \"hybrid\""));
    assert!(hybrid.contains("cloud_opt_in = true"));
    assert!(hybrid.contains("kind = \"openai_compatible\""));
    assert!(hybrid.contains("kind = \"nvidia_nim\""));
    assert!(!hybrid.contains("nvapi-"));
    assert!(!hybrid.contains("API_KEY ="));
}

#[tokio::test]
async fn nvidia_complete_sends_bearer_and_parses_response() {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/v1/chat/completions", post(recording_complete_handler))
        .with_state(RecordingState {
            requests: recorded.clone(),
        });
    let (base_url, handle) = spawn_mock(app).await;
    let app = build_router(test_config(vec![nvidia_spec(
        &base_url,
        Some(KEY),
        1000,
        MODEL,
    )]))
    .unwrap();

    let response = app
        .clone()
        .oneshot(gateway_post(&chat_body(MODEL, false, Some(0.5))))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "nvidia-nim");
    let body: Value = serde_json::from_str(&response_text(response).await).unwrap();
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["choices"][0]["message"]["content"], "NVIDIA NIM says hello");
    assert_eq!(body["choices"][0]["finish_reason"], "stop");

    let requests = recorded.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, format!("Bearer {KEY}"));
    assert_eq!(requests[0].1["model"], MODEL);
    assert_eq!(requests[0].1["stream"], false);
    assert_eq!(requests[0].1["temperature"], 0.5);
    assert_eq!(requests[0].1["messages"][0]["content"], "Hallo");
    assert!(requests[0].1.get("chat_template_kwargs").is_none());
    assert!(requests[0].1.get("max_tokens").is_none());

    let models = app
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
    assert_eq!(models.status(), StatusCode::OK);
    let models_body: Value = serde_json::from_str(&response_text(models).await).unwrap();
    let item = &models_body["data"][0];
    assert_eq!(item["id"], MODEL);
    assert_eq!(item["provider"], "nvidia-nim");
    assert_eq!(item["key_required"], true);
    assert_eq!(item["key_present"], true);
    assert_eq!(item["available"], true);
    handle.abort();
}

#[tokio::test]
async fn nvidia_streaming_parses_sse_and_ignores_reasoning() {
    let app = Router::new().route("/v1/chat/completions", post(sse_handler));
    let (base_url, handle) = spawn_mock(app).await;

    let provider = nvidia_spec(&base_url, Some(KEY), 2000, MODEL)
        .build()
        .unwrap();
    let mut stream = provider
        .stream(&chat_request(true, None))
        .await
        .unwrap();
    let mut chunks = Vec::new();
    while let Some(chunk) = stream.next().await {
        chunks.push(chunk.unwrap().content);
    }
    assert_eq!(chunks, vec!["NVIDIA ".to_string(), "NIM ok".to_string()]);
    assert!(!chunks.join("").contains("hidden"));

    let app = build_router(test_config(vec![nvidia_spec(
        &base_url,
        Some(KEY),
        2000,
        MODEL,
    )]))
    .unwrap();
    let response = app
        .oneshot(gateway_post(&chat_body(MODEL, true, None)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    let body = response_text(response).await;
    assert!(!body.contains("hidden"));
    let role = body.find("\"role\":\"assistant\"").unwrap();
    let first = body.find("NVIDIA ").unwrap();
    let second = body.find("NIM ok").unwrap();
    let finish = body.find("\"finish_reason\":\"stop\"").unwrap();
    let done = body.find("[DONE]").unwrap();
    assert!(role < first);
    assert!(first < second);
    assert!(second < finish);
    assert!(finish < done);
    handle.abort();
}

#[tokio::test]
async fn nvidia_http_errors_are_classified_redacted_and_structured() {
    // 401: authentication error with key echo and request id.
    let (base_url, handle) = spawn_reply(
        StatusCode::UNAUTHORIZED,
        vec![("nvcf-reqid".to_string(), "req-auth-1".to_string())],
        json!({
            "error": {
                "message": format!("invalid api key {KEY}"),
                "code": "invalid_api_key",
                "type": "authentication_error"
            }
        })
        .to_string(),
        0,
    )
    .await;
    let provider = nvidia_spec(&base_url, Some(KEY), 1000, MODEL)
        .build()
        .unwrap();
    match provider.complete(&chat_request(false, None)).await {
        Err(ProviderError::Http { status, body }) => {
            assert_eq!(status, 401);
            assert!(body.starts_with("authentication"));
            assert!(body.contains("request_id=req-auth-1"));
            assert!(body.contains("invalid_api_key"));
            assert!(!body.contains(KEY));
            assert!(!body.contains("nvapi-"));
            assert!(body.chars().count() < 450);
        }
        other => panic!("unexpected result: {other:?}"),
    }
    handle.abort();

    // 429: rate limit with Retry-After preserved.
    let (base_url, handle) = spawn_reply(
        StatusCode::TOO_MANY_REQUESTS,
        vec![("retry-after".to_string(), "17".to_string())],
        json!({"error": {"message": "too many requests", "code": "rate_limit"}}).to_string(),
        0,
    )
    .await;
    let provider = nvidia_spec(&base_url, Some(KEY), 1000, MODEL)
        .build()
        .unwrap();
    match provider.complete(&chat_request(false, None)).await {
        Err(ProviderError::Http { status, body }) => {
            assert_eq!(status, 429);
            assert!(body.contains("rate_limited"));
            assert!(body.contains("retry_after=17"));
            assert!(body.contains("rate_limit"));
        }
        other => panic!("unexpected result: {other:?}"),
    }
    handle.abort();

    // 404: model/function not found in this account.
    let (base_url, handle) = spawn_reply(
        StatusCode::NOT_FOUND,
        Vec::new(),
        json!({"detail": "Function not found for account"}).to_string(),
        0,
    )
    .await;
    let provider = nvidia_spec(&base_url, Some(KEY), 1000, MODEL)
        .build()
        .unwrap();
    match provider.complete(&chat_request(false, None)).await {
        Err(ProviderError::Http { status, body }) => {
            assert_eq!(status, 404);
            assert!(body.contains("model_not_found"));
            assert!(body.contains("Function not found for account"));
        }
        other => panic!("unexpected result: {other:?}"),
    }
    handle.abort();

    // 503: server error for streaming is returned before a stream starts.
    let (base_url, handle) = spawn_reply(
        StatusCode::SERVICE_UNAVAILABLE,
        Vec::new(),
        "upstream unavailable".to_string(),
        0,
    )
    .await;
    let provider = nvidia_spec(&base_url, Some(KEY), 1000, MODEL)
        .build()
        .unwrap();
    match provider.stream(&chat_request(true, None)).await {
        Err(ProviderError::Http { status, body }) => {
            assert_eq!(status, 503);
            assert!(body.contains("server_error"));
        }
        Err(other) => panic!("unexpected error: {other:?}"),
        Ok(_) => panic!("expected HTTP error"),
    }
    handle.abort();

    // 200 with a wrong payload shape is a protocol error, not an empty answer.
    let (base_url, handle) = spawn_reply(
        StatusCode::OK,
        vec![("content-type".to_string(), "application/json".to_string())],
        json!({"unexpected": true}).to_string(),
        0,
    )
    .await;
    let provider = nvidia_spec(&base_url, Some(KEY), 1000, MODEL)
        .build()
        .unwrap();
    match provider.complete(&chat_request(false, None)).await {
        Err(ProviderError::Protocol(message)) => assert!(message.contains("no choices")),
        other => panic!("unexpected result: {other:?}"),
    }
    handle.abort();

    let (base_url, handle) = spawn_reply(
        StatusCode::OK,
        Vec::new(),
        "not json".to_string(),
        0,
    )
    .await;
    let provider = nvidia_spec(&base_url, Some(KEY), 1000, MODEL)
        .build()
        .unwrap();
    assert!(matches!(
        provider.complete(&chat_request(false, None)).await,
        Err(ProviderError::Protocol(_))
    ));
    handle.abort();
}

#[tokio::test]
async fn nvidia_timeout_maps_to_provider_timeout_and_gateway_502() {
    let (base_url, handle) = spawn_reply(
        StatusCode::OK,
        Vec::new(),
        json!({"choices": [{"message": {"content": "late"}, "finish_reason": "stop"}]})
            .to_string(),
        400,
    )
    .await;
    let spec = nvidia_spec(&base_url, Some(KEY), 50, MODEL);
    let built = spec.build().unwrap();
    assert_eq!(built.timeout_hint(), Some(Duration::from_millis(50)));
    assert!(built.requires_key());
    assert!(built.key_present());
    assert!(matches!(
        built.complete(&chat_request(false, None)).await,
        Err(ProviderError::Timeout)
    ));

    let app = build_router(test_config(vec![nvidia_spec(
        &base_url,
        Some(KEY),
        40,
        MODEL,
    )]))
    .unwrap();
    let response = app
        .oneshot(gateway_post(&chat_body(MODEL, false, None)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = response_text(response).await;
    assert!(body.contains("all_providers_failed"));
    assert!(body.contains("timed out"));
    handle.abort();
}

#[tokio::test]
async fn nvidia_stream_cancellation_closes_upstream_connection() {
    let (dropped_tx, dropped_rx) = oneshot::channel();
    let state = CancelState {
        dropped: Arc::new(Mutex::new(Some(dropped_tx))),
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(cancel_handler))
        .with_state(state);
    let (base_url, handle) = spawn_mock(app).await;
    let provider = nvidia_spec(&base_url, Some(KEY), 5000, MODEL)
        .build()
        .unwrap();
    let mut stream = provider
        .stream(&chat_request(true, None))
        .await
        .unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert!(first.content.starts_with("chunk-"));
    drop(stream);
    let dropped = tokio::time::timeout(Duration::from_secs(3), dropped_rx)
        .await
        .expect("upstream did not observe client cancellation");
    assert!(dropped.is_ok());
    handle.abort();
}

#[tokio::test]
async fn nvidia_provider_falls_back_only_along_configured_chain() {
    let (base_url, handle) = spawn_reply(
        StatusCode::INTERNAL_SERVER_ERROR,
        Vec::new(),
        json!({"error": {"message": "nvidia outage", "code": "internal"}}).to_string(),
        0,
    )
    .await;

    let app = build_router(test_config(vec![
        nvidia_spec(&base_url, Some(KEY), 1000, MODEL),
        mock_spec("mock-fallback", MODEL, MockBehavior::Success),
    ]))
    .unwrap();
    let response = app
        .oneshot(gateway_post(&chat_body(MODEL, false, None)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "mock-fallback");
    let body = response_text(response).await;
    assert!(body.contains("FERRUM mock: Hallo"));
    handle.abort();

    let (base_url, handle) = spawn_reply(
        StatusCode::INTERNAL_SERVER_ERROR,
        Vec::new(),
        json!({"error": {"message": "nvidia outage", "code": "internal"}}).to_string(),
        0,
    )
    .await;
    let app = build_router(test_config(vec![nvidia_spec(
        &base_url,
        Some(KEY),
        1000,
        MODEL,
    )]))
    .unwrap();
    let response = app
        .oneshot(gateway_post(&chat_body(MODEL, false, None)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = response_text(response).await;
    assert!(body.contains("all_providers_failed"));
    assert!(body.contains("server_error"));
    handle.abort();
}

#[tokio::test]
async fn nvidia_provider_without_key_is_skipped_and_mock_keeps_working() {
    let config = test_config(vec![
        nvidia_spec("http://127.0.0.1:9/v1", None, 1000, MODEL),
        mock_spec("mock-fallback", MODEL, MockBehavior::Success),
    ]);
    assert_eq!(config.missing_key_providers(), vec!["nvidia-nim".to_string()]);
    let app = build_router(config).unwrap();
    let response = app
        .oneshot(gateway_post(&chat_body(MODEL, false, None)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "mock-fallback");
    assert!(response_text(response).await.contains("FERRUM mock: Hallo"));

    let config = test_config(vec![nvidia_spec(
        "http://127.0.0.1:9/v1",
        None,
        1000,
        MODEL,
    )]);
    assert_eq!(config.missing_key_providers(), vec!["nvidia-nim".to_string()]);
    let app = build_router(config).unwrap();
    let response = app
        .oneshot(gateway_post(&chat_body(MODEL, false, None)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = response_text(response).await;
    assert!(body.contains("no_provider_available"));
    assert!(body.contains("no key configured"));
}

#[test]
fn nvidia_base_url_validation_rejects_unsafe_or_malformed_urls() {
    let invalid = [
        "http://integrate.api.nvidia.com/v1",
        "https://user:pass@integrate.api.nvidia.com/v1",
        "https://integrate.api.nvidia.com/v1?token=1",
        "https://integrate.api.nvidia.com/v1#frag",
        "https://integrate.api.nvidia.com/chat/completions",
        "https://integrate.api.nvidia.com/",
        "not-a-url",
    ];
    for url in invalid {
        let config = test_config(vec![nvidia_spec(url, Some(KEY), 1000, MODEL)]);
        let result = build_router(config);
        assert!(result.is_err(), "expected rejection for {url}");
    }

    assert!(build_router(test_config(vec![nvidia_spec(
        "https://integrate.api.nvidia.com/v1/",
        Some(KEY),
        1000,
        MODEL,
    )]))
    .is_ok());
    assert!(build_router(test_config(vec![nvidia_spec(
        "http://localhost:8000/v1",
        Some(KEY),
        1000,
        MODEL,
    )]))
    .is_ok());
    assert!(build_router(test_config(vec![nvidia_spec(
        "http://127.0.0.1:8000/v1",
        Some(KEY),
        1000,
        MODEL,
    )]))
    .is_ok());
    assert!(build_router(test_config(vec![nvidia_spec(
        "https://integrate.api.nvidia.com/v1",
        Some(KEY),
        1000,
        "   ",
    )]))
    .is_err());
}

#[test]
fn config_load_reads_nvidia_provider_from_env_then_key_store() {
    let directory = tempfile::tempdir().unwrap();
    let token_env = "FERRUM_TEST_NVIDIA_GATEWAY_TOKEN_7F3A";
    let key_env = "FERRUM_TEST_NVIDIA_KEY_7F3A";
    let config_path = directory.path().join("gateway.toml");
    let toml = format!(
        r#"
[server]
bind = "127.0.0.1"

[auth]
token_env = "{token_env}"

[[providers]]
name = "nvidia-nim"
kind = "nvidia_nim"
model = "nvidia/test-model"
api_key_env = "{key_env}"
timeout_ms = 1500
"#
    );
    std::fs::write(&config_path, &toml).unwrap();

    std::env::set_var(token_env, "test-token");
    std::env::set_var(key_env, "nvapi-env-key-1111");
    let config = Config::load(&config_path).unwrap();
    match &config.providers[0] {
        ProviderSpec::NvidiaNim {
            name,
            base_url,
            model,
            api_key,
            requires_key,
            timeout,
            enable_thinking,
            max_tokens,
        } => {
            assert_eq!(name, "nvidia-nim");
            assert_eq!(base_url, "https://integrate.api.nvidia.com/v1");
            assert_eq!(model, "nvidia/test-model");
            assert_eq!(api_key.as_deref(), Some("nvapi-env-key-1111"));
            assert!(*requires_key);
            assert_eq!(*timeout, Duration::from_millis(1500));
            assert_eq!(*enable_thinking, None);
            assert_eq!(*max_tokens, None);
        }
        other => panic!("unexpected provider: {other:?}"),
    }
    assert!(config.missing_key_providers().is_empty());

    std::env::remove_var(key_env);
    let runtime_dir = directory.path().join("runtime");
    std::env::set_var("FERRUM_RUNTIME_DIR", &runtime_dir);
    std::env::set_var("FERRUM_KEY_STORE", "file");
    let store = FileKeyStore::new(runtime_dir.join("keys.json"));
    store.set("nvidia-nim", "nvapi-store-key-2222").unwrap();
    let config = Config::load(&config_path).unwrap();
    match &config.providers[0] {
        ProviderSpec::NvidiaNim { api_key, .. } => {
            assert_eq!(api_key.as_deref(), Some("nvapi-store-key-2222"))
        }
        other => panic!("unexpected provider: {other:?}"),
    }

    assert!(store.remove("nvidia-nim").unwrap());
    let empty_runtime = directory.path().join("empty-runtime");
    std::env::set_var("FERRUM_RUNTIME_DIR", &empty_runtime);
    let config = Config::load(&config_path).unwrap();
    assert_eq!(config.missing_key_providers(), vec!["nvidia-nim".to_string()]);

    std::env::remove_var("FERRUM_RUNTIME_DIR");
    std::env::remove_var("FERRUM_KEY_STORE");
    std::env::remove_var(token_env);
}

#[tokio::test]
async fn nvidia_request_options_are_sent_only_when_configured() {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/v1/chat/completions", post(recording_complete_handler))
        .with_state(RecordingState {
            requests: recorded.clone(),
        });
    let (base_url, handle) = spawn_mock(app).await;
    let mut spec = nvidia_spec(&base_url, Some(KEY), 1000, MODEL);
    if let ProviderSpec::NvidiaNim {
        enable_thinking,
        max_tokens,
        ..
    } = &mut spec
    {
        *enable_thinking = Some(false);
        *max_tokens = Some(128);
    }
    let app = build_router(test_config(vec![spec])).unwrap();
    let response = app
        .oneshot(gateway_post(&chat_body(MODEL, false, None)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let requests = recorded.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].1["chat_template_kwargs"]["enable_thinking"], false);
    assert_eq!(requests[0].1["max_tokens"], 128);
    handle.abort();
}

#[tokio::test]
async fn nvidia_model_selection_routes_between_configured_models() {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/v1/chat/completions", post(recording_complete_handler))
        .with_state(RecordingState {
            requests: recorded.clone(),
        });
    let (base_url, handle) = spawn_mock(app).await;
    let app = build_router(test_config(vec![
        nvidia_spec_named("nvidia-a", &base_url, Some(KEY), 1000, "meta/llama-a"),
        nvidia_spec_named("nvidia-b", &base_url, Some(KEY), 1000, MODEL),
    ]))
    .unwrap();
    let response = app
        .oneshot(gateway_post(&chat_body(MODEL, false, None)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "nvidia-b");
    let requests = recorded.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].1["model"], MODEL);
    handle.abort();
}

#[tokio::test]
async fn local_ollama_provider_still_works_next_to_nvidia() {
    let local_requests = Arc::new(Mutex::new(Vec::new()));
    let local_app = Router::new()
        .route("/v1/chat/completions", post(local_ollama_handler))
        .with_state(LocalOllamaState {
            requests: local_requests.clone(),
        });
    let (local_base, local_handle) = spawn_mock(local_app).await;
    let (nvidia_base, nvidia_handle) = spawn_reply(
        StatusCode::INTERNAL_SERVER_ERROR,
        Vec::new(),
        "must not be used".to_string(),
        0,
    )
    .await;
    let app = build_router(test_config(vec![
        nvidia_spec(&nvidia_base, Some(KEY), 1000, MODEL),
        local_ollama_spec(&local_base, "ferrum-qwen:4b"),
    ]))
    .unwrap();

    let response = app
        .clone()
        .oneshot(gateway_post(&chat_body("ferrum-qwen:4b", false, None)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "local-ollama");
    let body: Value = serde_json::from_str(&response_text(response).await).unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "local ollama ok");
    {
        let requests = local_requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "");
        assert_eq!(requests[0].1, "/v1/chat/completions");
        assert_eq!(requests[0].2["model"], "ferrum-qwen:4b");
        assert_eq!(requests[0].2["stream"], false);
    }

    let response = app
        .oneshot(gateway_post(&chat_body("ferrum-qwen:4b", true, None)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stream_body = response_text(response).await;
    assert!(stream_body.contains("local "));
    assert!(stream_body.contains("ollama ok"));
    assert!(stream_body.contains("[DONE]"));
    assert!(!stream_body.contains("must not be used"));
    local_handle.abort();
    nvidia_handle.abort();
}

#[tokio::test]
async fn nvidia_gateway_stream_budget_timeout_emits_sse_error_and_done() {
    let app = Router::new().route("/v1/chat/completions", post(slow_stream_handler));
    let (base_url, handle) = spawn_mock(app).await;
    let mut config = test_config(vec![nvidia_spec(&base_url, Some(KEY), 5000, MODEL)]);
    config.request_budget = Duration::from_millis(120);
    let app = build_router(config).unwrap();
    let response = app
        .oneshot(gateway_post(&chat_body(MODEL, true, None)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_text(response).await;
    assert!(body.contains("NVIDIA start"));
    assert!(body.contains("request budget of 120 ms exceeded during stream"));
    assert!(body.contains("\"code\":\"all_providers_failed\""));
    assert!(body.contains("\"finish_reason\":\"stop\""));
    assert!(body.contains("[DONE]"));
    handle.abort();
}

#[tokio::test]
async fn nvidia_gateway_cancellation_closes_upstream_connection() {
    let (dropped_tx, dropped_rx) = oneshot::channel();
    let state = CancelState {
        dropped: Arc::new(Mutex::new(Some(dropped_tx))),
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(cancel_handler))
        .with_state(state);
    let (base_url, handle) = spawn_mock(app).await;
    let app = build_router(test_config(vec![nvidia_spec(
        &base_url,
        Some(KEY),
        5000,
        MODEL,
    )]))
    .unwrap();
    let response = app
        .oneshot(gateway_post(&chat_body(MODEL, true, None)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let first = body
        .frame()
        .await
        .expect("first SSE frame")
        .expect("first SSE frame ok");
    let bytes = first.into_data().expect("first SSE frame carries data");
    assert!(String::from_utf8_lossy(&bytes).contains("assistant"));
    drop(body);
    let dropped = tokio::time::timeout(Duration::from_secs(3), dropped_rx)
        .await
        .expect("gateway cancellation did not reach upstream");
    assert!(dropped.is_ok());
    handle.abort();
}

#[tokio::test]
async fn nvidia_error_response_and_audit_do_not_leak_secrets() {
    let directory = tempfile::tempdir().unwrap();
    let audit_path = directory.path().join("audit.jsonl");
    let (base_url, handle) = spawn_reply(
        StatusCode::UNAUTHORIZED,
        vec![("nvcf-reqid".to_string(), "req-leak-test".to_string())],
        json!({
            "error": {
                "message": format!("bad key {KEY}"),
                "code": "invalid_api_key"
            }
        })
        .to_string(),
        0,
    )
    .await;
    let mut config = test_config(vec![nvidia_spec(&base_url, Some(KEY), 1000, MODEL)]);
    config.audit_log = Some(audit_path.clone());
    let app = build_router(config).unwrap();
    let secret_prompt = "unit-test-prompt-xyz";
    let body = json!({
        "model": MODEL,
        "messages": [{"role": "user", "content": secret_prompt}],
        "allow_cloud_context": true
    })
    .to_string();
    let response = app.oneshot(gateway_post(&body)).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let response_body = response_text(response).await;
    assert!(response_body.contains("all_providers_failed"));
    assert!(response_body.contains("authentication"));
    assert!(response_body.contains("invalid_api_key"));
    assert!(!response_body.contains(KEY));
    assert!(!response_body.contains("nvapi-"));
    assert!(!response_body.contains(secret_prompt));

    let logged = std::fs::read_to_string(&audit_path).unwrap();
    assert!(logged.contains("\"provider\":\"nvidia-nim\""));
    assert!(logged.contains("\"result\":\"error\""));
    assert!(logged.contains("authentication"));
    assert!(!logged.contains(KEY));
    assert!(!logged.contains("nvapi-"));
    assert!(!logged.contains(secret_prompt));
    handle.abort();
}

#[test]
fn config_load_supports_model_env_options_and_opt_in_lightning_config() {
    let directory = tempfile::tempdir().unwrap();
    let token_env = "FERRUM_TEST_NVIDIA_OPTS_TOKEN_91C4";
    let key_env = "FERRUM_TEST_NVIDIA_OPTS_KEY_91C4";
    let model_env = "FERRUM_TEST_NVIDIA_OPTS_MODEL_91C4";
    std::env::set_var(token_env, "test-token");
    std::env::set_var(key_env, "nvapi-options-key");
    std::env::set_var(model_env, "meta/llama-env-selected");

    let config_path = directory.path().join("gateway-options.toml");
    let toml = format!(
        r#"
[server]
bind = "127.0.0.1"
[auth]
token_env = "{token_env}"
[[providers]]
name = "nvidia-nim"
kind = "nvidia_nim"
model = "nvidia/fallback-model"
model_env = "{model_env}"
api_key_env = "{key_env}"
timeout_ms = 2500
enable_thinking = false
max_tokens = 64
"#
    );
    std::fs::write(&config_path, &toml).unwrap();
    let config = Config::load(&config_path).unwrap();
    match &config.providers[0] {
        ProviderSpec::NvidiaNim {
            name,
            base_url,
            model,
            api_key,
            requires_key,
            timeout,
            enable_thinking,
            max_tokens,
        } => {
            assert_eq!(name, "nvidia-nim");
            assert_eq!(base_url, "https://integrate.api.nvidia.com/v1");
            assert_eq!(model, "meta/llama-env-selected");
            assert_eq!(api_key.as_deref(), Some("nvapi-options-key"));
            assert!(*requires_key);
            assert_eq!(*timeout, Duration::from_millis(2500));
            assert_eq!(*enable_thinking, Some(false));
            assert_eq!(*max_tokens, Some(64));
        }
        other => panic!("unexpected provider: {other:?}"),
    }

    std::env::remove_var(model_env);
    let missing_path = directory.path().join("missing-model.toml");
    let missing = format!(
        r#"
[server]
bind = "127.0.0.1"
[auth]
token_env = "{token_env}"
[[providers]]
name = "nvidia-nim"
kind = "nvidia_nim"
api_key_env = "{key_env}"
"#
    );
    std::fs::write(&missing_path, &missing).unwrap();
    assert!(Config::load(&missing_path).is_err());

    let zero_path = directory.path().join("zero-tokens.toml");
    let zero = format!(
        r#"
[server]
bind = "127.0.0.1"
[auth]
token_env = "{token_env}"
[[providers]]
name = "nvidia-nim"
kind = "nvidia_nim"
model = "nvidia/nemotron-3.5-lightning-30b-a3b"
api_key_env = "{key_env}"
max_tokens = 0
"#
    );
    std::fs::write(&zero_path, &zero).unwrap();
    assert!(Config::load(&zero_path).is_err());

    let raw = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config/ferrum-gateway.nvidia.example.toml"
    ))
    .unwrap();
    let opt_in_text = raw
        .replace(
            "token_env = \"FERRUM_GATEWAY_TOKEN\"",
            &format!("token_env = \"{token_env}\""),
        )
        .replace(
            "api_key_env = \"NVIDIA_API_KEY\"",
            &format!("api_key_env = \"{key_env}\""),
        );
    let opt_in_path = directory.path().join("opt-in.toml");
    std::fs::write(&opt_in_path, opt_in_text).unwrap();
    let opt_in = Config::load(&opt_in_path).unwrap();
    assert_eq!(opt_in.providers.len(), 1);
    match &opt_in.providers[0] {
        ProviderSpec::NvidiaNim {
            name,
            base_url,
            model,
            enable_thinking,
            max_tokens,
            ..
        } => {
            assert_eq!(name, "nvidia-nim");
            assert_eq!(base_url, "https://integrate.api.nvidia.com/v1");
            assert_eq!(model, "nvidia/nemotron-3.5-lightning-30b-a3b");
            assert_eq!(*enable_thinking, Some(false));
            assert_eq!(*max_tokens, Some(128));
        }
        other => panic!("unexpected provider: {other:?}"),
    }

    std::env::remove_var(key_env);
    std::env::remove_var(token_env);
}
