use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
    time::Duration,
};

use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
    Router,
};
use ferrum_gateway::{
    build_router,
    config::{Config, ProviderSpec},
    keys::{FileKeyStore, KeyStore},
    providers::mock::MockBehavior,
    usage::UsageTracker,
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

fn mock(name: &str, model: &str, behavior: MockBehavior, delay_ms: u64) -> ProviderSpec {
    ProviderSpec::Mock {
        name: name.to_string(),
        model: model.to_string(),
        behavior,
        delay: Duration::from_millis(delay_ms),
        timeout: None,
    }
}

fn test_config(providers: Vec<ProviderSpec>) -> Config {
    Config::for_test(
        "test-token",
        providers,
        8192,
        Duration::from_millis(1000),
    )
}

fn request(method: Method, uri: &str, body: Option<&str>) -> Request<Body> {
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

fn chat_body(model: &str) -> String {
    format!(
        r#"{{"model":"{model}","messages":[{{"role":"user","content":"Hallo"}}]}}"#
    )
}

async fn text(response: axum::response::Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

async fn json(response: axum::response::Response) -> Value {
    serde_json::from_str(&text(response).await).unwrap()
}

async fn call(app: &Router, request: Request<Body>) -> axum::response::Response {
    app.clone().oneshot(request).await.unwrap()
}

#[test]
fn file_key_store_never_writes_plaintext_and_uses_0600() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("keys.json");
    let store = FileKeyStore::new(path.clone());
    let secret = "sk-test-SECRET-value-1234";

    assert!(store.get("local-openai").unwrap().is_none());
    store.set("local-openai", secret).unwrap();

    let raw = fs::read_to_string(&path).unwrap();
    assert!(!raw.contains(secret));
    assert!(!raw.contains("SECRET"));
    assert!(raw.contains("local-openai"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let entries = store.list().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "local-openai");
    assert_eq!(entries[0].last_four, "1234");
    assert!(!format!("{:?}", entries[0]).contains("SECRET"));
    assert_eq!(store.get("local-openai").unwrap().as_deref(), Some(secret));

    assert!(store.remove("local-openai").unwrap());
    assert!(store.get("local-openai").unwrap().is_none());
    assert!(store.set("bad name", "x").is_err());
    assert!(store.set("local-openai", "   ").is_err());
}

#[test]
fn key_cli_lists_only_name_and_last_four_and_rejects_secret_argument() {
    let directory = tempfile::tempdir().unwrap();
    let store = FileKeyStore::new(directory.path().join("keys.json"));
    let secret = "sk-cli-SECRET-9876";
    store.set("local-openai", secret).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ferrum-gateway"))
        .args(["key", "list"])
        .env("FERRUM_RUNTIME_DIR", directory.path())
        .env("FERRUM_KEY_STORE", "file")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("local-openai"));
    assert!(stdout.contains("****9876"));
    assert!(!stdout.contains(secret));
    assert!(!stdout.contains("SECRET"));

    let rejected = Command::new(env!("CARGO_BIN_EXE_ferrum-gateway"))
        .args(["key", "set", "local-openai", secret])
        .env("FERRUM_RUNTIME_DIR", directory.path())
        .env("FERRUM_KEY_STORE", "file")
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(stderr.contains("never as an argument"));
    assert_eq!(
        store.get("local-openai").unwrap().as_deref(),
        Some(secret)
    );
}

#[test]
fn key_cli_set_update_remove_via_stdin_never_leaks_secret() {
    let directory = tempfile::tempdir().unwrap();
    let store = FileKeyStore::new(directory.path().join("keys.json"));
    let first = "nvapi-cli-FAKE-1111";
    let second = "nvapi-cli-FAKE-2222";

    let run = |args: &[&str], input: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ferrum-gateway"))
            .args(args)
            .env("FERRUM_RUNTIME_DIR", directory.path())
            .env("FERRUM_KEY_STORE", "file")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        drop(child.stdin.take());
        child.wait_with_output().unwrap()
    };

    let created = run(&["key", "set", "nvidia-nim"], &format!("{first}\n"));
    assert!(created.status.success());
    let stdout = String::from_utf8_lossy(&created.stdout);
    let stderr = String::from_utf8_lossy(&created.stderr);
    assert!(!stdout.contains(first));
    assert!(!stderr.contains(first));
    assert!(stdout.contains("Länge: "));
    assert!(stdout.contains("Format: nvapi--Präfix erkannt"));
    assert_eq!(store.get("nvidia-nim").unwrap().as_deref(), Some(first));

    let listed = run(&["key", "list"], "");
    assert!(listed.status.success());
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(stdout.contains("nvidia-nim\t****1111"));
    assert!(!stdout.contains(first));

    let updated = run(&["key", "set", "nvidia-nim"], &format!("{second}\n"));
    assert!(updated.status.success());
    assert_eq!(store.get("nvidia-nim").unwrap().as_deref(), Some(second));
    let listed = run(&["key", "list"], "");
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(stdout.contains("nvidia-nim\t****2222"));
    assert!(!stdout.contains("1111"));
    assert!(!stdout.contains(second));

    let raw = fs::read_to_string(directory.path().join("keys.json")).unwrap();
    assert!(!raw.contains(first));
    assert!(!raw.contains(second));

    let removed = run(&["key", "remove", "nvidia-nim"], "");
    assert!(removed.status.success());
    assert!(store.get("nvidia-nim").unwrap().is_none());
    let listed = run(&["key", "list"], "");
    assert!(!String::from_utf8_lossy(&listed.stdout).contains("nvidia-nim"));
}

#[test]
fn key_cli_rejects_invalid_secret_shapes_without_echo_or_storage() {
    let directory = tempfile::tempdir().unwrap();
    let store = FileKeyStore::new(directory.path().join("keys.json"));
    let run = |input: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ferrum-gateway"))
            .args(["key", "set", "nvidia-nim"])
            .env("FERRUM_RUNTIME_DIR", directory.path())
            .env("FERRUM_KEY_STORE", "file")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        drop(child.stdin.take());
        child.wait_with_output().unwrap()
    };

    let short = run("nvapi-x\n");
    assert!(!short.status.success());
    let short_err = String::from_utf8_lossy(&short.stderr);
    assert!(short_err.contains("too short"));
    assert!(!short_err.contains("nvapi-x"));

    let spaced = run("nvapi-secret with space\n");
    assert!(!spaced.status.success());
    let spaced_err = String::from_utf8_lossy(&spaced.stderr);
    assert!(spaced_err.contains("whitespace"));
    assert!(!spaced_err.contains("nvapi-secret"));

    let empty = run("   \n");
    assert!(!empty.status.success());
    assert!(String::from_utf8_lossy(&empty.stderr).contains("must not be empty"));

    assert!(store.get("nvidia-nim").unwrap().is_none());
}

#[test]
fn usage_cli_prints_today_counters() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("usage.json");
    let tracker = UsageTracker::new(Some(path.clone()), 100, 10);
    tracker.begin_request("ferrum-mock-1", 3).unwrap();
    tracker.add_completion("ferrum-mock-1", 4);

    let output = Command::new(env!("CARGO_BIN_EXE_ferrum-gateway"))
        .args(["usage", "--usage-file", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Datum:"));
    assert!(stdout.contains("ferrum-mock-1"));
    assert!(stdout.contains("Gesamt"));
    assert!(stdout.contains("7"));
}

#[tokio::test]
async fn models_endpoint_matches_openai_format_and_marks_key_and_default() {
    let mut config = test_config(vec![
        mock("mock-primary", "mock-model", MockBehavior::Success, 0),
        ProviderSpec::OpenAiCompatible {
            name: "local-openai".to_string(),
            base_url: "http://127.0.0.1:9/v1".to_string(),
            model: "local-model".to_string(),
            api_key: None,
            requires_key: true,
            timeout: Duration::from_millis(200),
        },
    ]);
    config.default_model = Some("mock-model".to_string());
    let app = build_router(config).unwrap();

    let response = call(
        &app,
        request(Method::GET, "/v1/models", None),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json(response).await;
    assert_eq!(body["object"], "list");
    let data = body["data"].as_array().unwrap();
    assert_eq!(data.len(), 2);
    for item in data {
        assert_eq!(item["object"], "model");
        assert!(item["created"].is_u64());
        assert!(item["owned_by"].is_string());
    }
    let mock_model = data.iter().find(|item| item["id"] == "mock-model").unwrap();
    assert_eq!(mock_model["default"], true);
    assert_eq!(mock_model["key_present"], true);
    assert_eq!(mock_model["key_required"], false);
    assert_eq!(mock_model["available"], true);

    let local_model = data.iter().find(|item| item["id"] == "local-model").unwrap();
    assert_eq!(local_model["default"], false);
    assert_eq!(local_model["key_present"], false);
    assert_eq!(local_model["key_required"], true);
    assert_eq!(local_model["available"], false);
    assert!(local_model["last_error_at"].is_null());

    let unauthorized = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn missing_key_provider_is_skipped_and_mock_still_answers() {
    let mut config = test_config(vec![
        ProviderSpec::OpenAiCompatible {
            name: "local-openai".to_string(),
            base_url: "http://127.0.0.1:9/v1".to_string(),
            model: "local-model".to_string(),
            api_key: None,
            requires_key: true,
            timeout: Duration::from_millis(200),
        },
        mock("mock-fallback", "local-model", MockBehavior::Success, 0),
    ]);
    config.default_model = Some("local-model".to_string());
    assert_eq!(config.missing_key_providers(), vec!["local-openai".to_string()]);
    let app = build_router(config).unwrap();

    let response = call(
        &app,
        request(
            Method::POST,
            "/v1/chat/completions",
            Some(&chat_body("local-model")),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ferrum-provider"], "mock-fallback");
    assert!(text(response).await.contains("FERRUM mock: Hallo"));

    let only_missing = build_router(test_config(vec![ProviderSpec::OpenAiCompatible {
        name: "local-openai".to_string(),
        base_url: "http://127.0.0.1:9/v1".to_string(),
        model: "local-model".to_string(),
        api_key: None,
        requires_key: true,
        timeout: Duration::from_millis(200),
    }]))
    .unwrap();
    let response = call(
        &only_missing,
        request(
            Method::POST,
            "/v1/chat/completions",
            Some(&chat_body("local-model")),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = text(response).await;
    assert!(body.contains("no_provider_available"));
    assert!(body.contains("no key configured"));
}

#[tokio::test]
async fn circuit_opens_after_three_failures_and_skips_provider() {
    let directory = tempfile::tempdir().unwrap();
    let audit_path = directory.path().join("audit.jsonl");
    let mut config = test_config(vec![
        mock("flaky", "ferrum-mock-1", MockBehavior::Error, 0),
        mock("fallback", "ferrum-mock-1", MockBehavior::Success, 0),
    ]);
    config.audit_log = Some(audit_path.clone());
    config.provider_cooldown = Duration::from_secs(60);
    let app = build_router(config).unwrap();

    for _ in 0..4 {
        let response = call(
            &app,
            request(
                Method::POST,
                "/v1/chat/completions",
                Some(&chat_body("ferrum-mock-1")),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-ferrum-provider"], "fallback");
    }

    let logged = fs::read_to_string(audit_path).unwrap();
    let flaky_attempts = logged
        .lines()
        .filter(|line| line.contains("\"provider\":\"flaky\"") && line.contains("\"result\":\"error\""))
        .count();
    let flaky_skips = logged
        .lines()
        .filter(|line| line.contains("\"provider\":\"flaky\"") && line.contains("\"result\":\"skipped\""))
        .count();
    let fallback_calls = logged
        .lines()
        .filter(|line| line.contains("\"provider\":\"fallback\""))
        .count();
    assert_eq!(flaky_attempts, 3);
    assert_eq!(flaky_skips, 1);
    assert_eq!(fallback_calls, 4);
    assert!(logged.contains("cooling down"));
}

#[tokio::test]
async fn half_open_allows_only_one_probe_and_reopens_on_failure() {
    let directory = tempfile::tempdir().unwrap();
    let audit_path = directory.path().join("audit.jsonl");
    let mut config = test_config(vec![
        mock("flaky", "ferrum-mock-1", MockBehavior::Error, 0),
        mock("fallback", "ferrum-mock-1", MockBehavior::Success, 0),
    ]);
    config.audit_log = Some(audit_path.clone());
    config.provider_cooldown = Duration::from_millis(60);
    let app = build_router(config).unwrap();

    for _ in 0..3 {
        assert_eq!(
            call(
                &app,
                request(
                    Method::POST,
                    "/v1/chat/completions",
                    Some(&chat_body("ferrum-mock-1")),
                ),
            )
            .await
            .status(),
            StatusCode::OK
        );
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        call(
            &app,
            request(
                Method::POST,
                "/v1/chat/completions",
                Some(&chat_body("ferrum-mock-1")),
            ),
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        call(
            &app,
            request(
                Method::POST,
                "/v1/chat/completions",
                Some(&chat_body("ferrum-mock-1")),
            ),
        )
        .await
        .status(),
        StatusCode::OK
    );

    let logged = fs::read_to_string(audit_path).unwrap();
    let flaky_attempts = logged
        .lines()
        .filter(|line| line.contains("\"provider\":\"flaky\"") && line.contains("\"result\":\"error\""))
        .count();
    let flaky_skips = logged
        .lines()
        .filter(|line| line.contains("\"provider\":\"flaky\"") && line.contains("\"result\":\"skipped\""))
        .count();
    assert_eq!(flaky_attempts, 4);
    assert_eq!(flaky_skips, 1);
}

#[tokio::test]
async fn request_budget_returns_clear_504_instead_of_hanging() {
    let mut config = test_config(vec![mock(
        "slow",
        "ferrum-mock-1",
        MockBehavior::Success,
        250,
    )]);
    config.request_timeout = Duration::from_millis(1000);
    config.request_budget = Duration::from_millis(40);
    let app = build_router(config).unwrap();
    let response = call(
        &app,
        request(
            Method::POST,
            "/v1/chat/completions",
            Some(&chat_body("ferrum-mock-1")),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    let body = text(response).await;
    assert!(body.contains("request_budget_exceeded"));
    assert!(body.contains("Request budget of 40 ms exceeded"));
}

#[tokio::test]
async fn daily_token_limit_returns_429_with_limit_and_persists_usage() {
    let directory = tempfile::tempdir().unwrap();
    let usage_path = directory.path().join("usage.json");
    let mut config = test_config(vec![mock(
        "mock",
        "ferrum-mock-1",
        MockBehavior::Success,
        0,
    )]);
    config.usage_file = Some(usage_path.clone());
    config.daily_token_limit = 5;
    config.daily_request_limit = 100;
    let app = build_router(config).unwrap();

    let first = call(
        &app,
        request(
            Method::POST,
            "/v1/chat/completions",
            Some(&chat_body("ferrum-mock-1")),
        ),
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK);

    let second = call(
        &app,
        request(
            Method::POST,
            "/v1/chat/completions",
            Some(&chat_body("ferrum-mock-1")),
        ),
    )
    .await;
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(second.headers().contains_key(header::RETRY_AFTER));
    let body = text(second).await;
    assert!(body.contains("daily_limit_exceeded"));
    assert!(body.contains("Daily token limit of 5 exceeded"));
    assert!(body.contains("ferrum-mock-1"));

    let persisted: Value =
        serde_json::from_str(&fs::read_to_string(&usage_path).unwrap()).unwrap();
    assert_eq!(persisted["models"]["ferrum-mock-1"]["requests"], 1);
    assert_eq!(persisted["models"]["ferrum-mock-1"]["prompt_tokens"], 2);
    assert_eq!(persisted["models"]["ferrum-mock-1"]["completion_tokens"], 5);
    assert_eq!(persisted["models"]["ferrum-mock-1"]["total_tokens"], 7);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&usage_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[tokio::test]
async fn daily_request_limit_returns_429_with_limit() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = test_config(vec![mock(
        "mock",
        "ferrum-mock-1",
        MockBehavior::Success,
        0,
    )]);
    config.usage_file = Some(directory.path().join("usage.json"));
    config.daily_token_limit = 100_000;
    config.daily_request_limit = 1;
    let app = build_router(config).unwrap();
    assert_eq!(
        call(
            &app,
            request(
                Method::POST,
                "/v1/chat/completions",
                Some(&chat_body("ferrum-mock-1")),
            ),
        )
        .await
        .status(),
        StatusCode::OK
    );
    let second = call(
        &app,
        request(
            Method::POST,
            "/v1/chat/completions",
            Some(&chat_body("ferrum-mock-1")),
        ),
    )
    .await;
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = text(second).await;
    assert!(body.contains("Daily request limit of 1 exceeded"));
}

async fn create_approval(app: &Router, action: &str) -> Value {
    let response = call(
        app,
        request(
            Method::POST,
            "/v1/approvals",
            Some(&json!({"action": action, "detail": "test"}).to_string()),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    json(response).await
}

#[tokio::test]
async fn approval_can_be_confirmed_and_denied() {
    let mut config = test_config(vec![mock(
        "mock",
        "ferrum-mock-1",
        MockBehavior::Success,
        0,
    )]);
    config.approval_ttl = Duration::from_secs(30);
    let app = build_router(config).unwrap();

    let created = create_approval(&app, "deploy-test").await;
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["status"], "pending");
    assert!(created["expires_at"].is_string());

    let decided = call(
        &app,
        request(
            Method::POST,
            &format!("/v1/approvals/{id}/decision"),
            Some(r#"{"approved":true}"#),
        ),
    )
    .await;
    assert_eq!(decided.status(), StatusCode::OK);
    let body = json(decided).await;
    assert_eq!(body["status"], "approved");
    assert!(body["reason"].is_null());

    let again = call(
        &app,
        request(
            Method::POST,
            &format!("/v1/approvals/{id}/decision"),
            Some(r#"{"approved":false}"#),
        ),
    )
    .await;
    assert_eq!(again.status(), StatusCode::CONFLICT);
    assert!(text(again).await.contains("approval_already_decided"));

    let waiting = create_approval(&app, "second-action").await;
    let wait_id = waiting["id"].as_str().unwrap().to_string();
    let waiter = {
        let app = app.clone();
        let uri = format!("/v1/approvals/{wait_id}/wait");
        tokio::spawn(async move {
            call(
                &app,
                request(Method::POST, &uri, Some("{}")),
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    let denied = call(
        &app,
        request(
            Method::POST,
            &format!("/v1/approvals/{wait_id}/decision"),
            Some(r#"{"approved":false}"#),
        ),
    )
    .await;
    assert_eq!(denied.status(), StatusCode::OK);
    assert_eq!(json(denied).await["status"], "denied");
    let waited = waiter.await.unwrap();
    assert_eq!(waited.status(), StatusCode::OK);
    let body = json(waited).await;
    assert_eq!(body["status"], "denied");
    assert_eq!(body["reason"], "denied by approver");
}

#[tokio::test]
async fn approval_expires_after_ttl() {
    let mut config = test_config(vec![mock(
        "mock",
        "ferrum-mock-1",
        MockBehavior::Success,
        0,
    )]);
    config.approval_ttl = Duration::from_millis(50);
    let app = build_router(config).unwrap();
    let created = create_approval(&app, "expire-test").await;
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["status"], "pending");

    tokio::time::sleep(Duration::from_millis(90)).await;
    let response = call(
        &app,
        request(Method::GET, &format!("/v1/approvals/{id}"), None),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json(response).await;
    assert_eq!(body["status"], "denied");
    assert_eq!(body["reason"], "expired after approval TTL");

    let response = call(
        &app,
        request(
            Method::POST,
            &format!("/v1/approvals/{id}/decision"),
            Some(r#"{"approved":true}"#),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
}
