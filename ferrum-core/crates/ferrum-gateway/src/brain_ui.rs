//! Optional same-origin UI for an explicitly launched desktop session.
//! No filesystem serving. The bootstrap capability and bearer are independent.
use std::sync::Arc;

use axum::{
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use ferrum_gateway::Config;
use serde_json::json;

fn asset(mime: &'static str, text: impl Into<String>, csp: &str) -> Response {
    (
        [
            ("content-type", mime),
            ("x-content-type-options", "nosniff"),
            ("referrer-policy", "no-referrer"),
            ("cache-control", "no-store"),
            ("cross-origin-resource-policy", "same-origin"),
            ("content-security-policy", csp),
        ],
        text.into(),
    )
        .into_response()
}

fn config_script(body: &serde_json::Value) -> String {
    format!(
        "window.__FERRUM_EMBEDDED__ = true;\nwindow.__FERRUM_CONFIG__ = {body};"
    )
}

fn permitted(headers: &HeaderMap, origin: &str, entry: &str) -> bool {
    let header = |key: &str| headers.get(key).and_then(|v| v.to_str().ok());
    header("origin") == Some(origin)
        && header("host") == origin.strip_prefix("http://")
        && header("x-ferrum-entry") == Some(entry)
}

/// Accepts only a loopback HTTP origin with an explicit numeric port.
fn normalize_voice_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let rest = trimmed.strip_prefix("http://")?;
    let (host, port) = rest.split_once(':')?;
    if host != "127.0.0.1" && host != "localhost" {
        return None;
    }
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let parsed: u16 = port.parse().ok()?;
    if parsed < 1024 {
        return None;
    }
    Some(format!("http://{host}:{parsed}"))
}

pub fn attach(app: Router, config: &Config, entry: String) -> Result<Router, std::io::Error> {
    let origin = format!("http://127.0.0.1:{}", config.port);
    if config.bind != "127.0.0.1"
        || config.allowed_origin != origin
        || entry.len() != 64
        || !entry.bytes().all(|b| b.is_ascii_hexdigit())
        || entry == config.token
    {
        return Err(std::io::Error::other(
            "Ungültige lokale Brain-Konfiguration",
        ));
    }
    let voice_url = std::env::var("FERRUM_VOICE_URL")
        .ok()
        .and_then(|value| normalize_voice_url(&value))
        .unwrap_or_else(|| "http://127.0.0.1:8788".to_string());
    let voice_token = std::env::var("FERRUM_VOICE_TOKEN")
        .unwrap_or_default()
        .trim()
        .to_string();
    let mut body = json!({"gatewayUrl":origin,"model":config.default_model(),"token":config.token,
        "configPath":"Lokale Sitzung","brain":true});
    if voice_token.len() >= 16 {
        body["voiceUrl"] = json!(voice_url);
        body["voiceToken"] = json!(voice_token);
    }
    let csp: Arc<str> = Arc::from(format!(
        "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self' {voice_url}; frame-ancestors 'none'; base-uri 'none'; object-src 'none'"
    ));
    let config_js: Arc<str> = Arc::from(config_script(&body));
    let mut router = app.route(
        "/brain/connect",
        post(move |headers: HeaderMap| {
            let body = body.clone();
            async move {
                if !permitted(&headers, &origin, &entry) {
                    return StatusCode::FORBIDDEN.into_response();
                }
                (
                    [
                        ("cache-control", "no-store"),
                        ("cross-origin-resource-policy", "same-origin"),
                    ],
                    Json(body),
                )
                    .into_response()
            }
        }),
    );
    macro_rules! route_asset {
        ($path:expr, $mime:literal, $text:expr) => {{
            let csp = csp.clone();
            router = router.route(
                $path,
                get(move || {
                    let csp = csp.clone();
                    async move { asset($mime, $text, &csp) }
                }),
            );
        }};
    }
    route_asset!("/", "text/html; charset=utf-8", include_str!("../../../../prototype/index.html"));
    route_asset!("/styles.css", "text/css", include_str!("../../../../prototype/styles.css"));
    let config_csp = csp.clone();
    router = router.route(
        "/ui-config.js",
        get(move || {
            let csp = config_csp.clone();
            let config_js = config_js.clone();
            async move { asset("text/javascript", config_js.to_string(), &csp) }
        }),
    );
    macro_rules! module {
        ($name:literal) => {
            route_asset!(
                concat!("/js/", $name, ".js"),
                "text/javascript; charset=utf-8",
                include_str!(concat!("../../../../prototype/js/", $name, ".js"))
            );
        };
    }
    module!("app");
    module!("brain");
    module!("brain-adapters");
    module!("contract");
    module!("audio");
    module!("voice");
    module!("voice-bridge");
    module!("lattice");
    module!("gateway");
    module!("telemetry");
    module!("visuals");
    Ok(router)
}

#[test]
fn config_script_contains_runtime_session_fields() {
    let body = json!({
        "gatewayUrl": "http://127.0.0.1:18787",
        "model": "ferrum-mock-1",
        "token": "test-gateway-token-placeholder",
        "configPath": "Lokale Sitzung",
        "brain": true,
        "voiceUrl": "http://127.0.0.1:8788",
        "voiceToken": "test-voice-token-placeholder"
    });
    let script = config_script(&body);
    assert!(script.contains("window.__FERRUM_EMBEDDED__ = true;"));
    assert!(script.contains("window.__FERRUM_CONFIG__ = {"));
    assert!(script.contains("\"gatewayUrl\":\"http://127.0.0.1:18787\""));
    assert!(script.contains("\"token\":\"test-gateway-token-placeholder\""));
    assert!(script.contains("\"voiceUrl\":\"http://127.0.0.1:8788\""));
    assert!(script.contains("\"voiceToken\":\"test-voice-token-placeholder\""));
    assert!(script.len() > 100);
}

#[test]
fn rejects_foreign_and_unpaired_requests() {
    let mut h = HeaderMap::new();
    let origin = "http://127.0.0.1:18787";
    h.insert("host", "127.0.0.1:18787".parse().unwrap());
    h.insert("origin", origin.parse().unwrap());
    assert!(!permitted(&h, origin, "example"));
    h.insert("x-ferrum-entry", "example".parse().unwrap());
    assert!(permitted(&h, origin, "example"));
    h.insert("origin", "http://localhost:3000".parse().unwrap());
    assert!(!permitted(&h, origin, "example"));
}

#[test]
fn accepts_only_loopback_voice_origins() {
    assert_eq!(
        normalize_voice_url("http://127.0.0.1:8788/"),
        Some("http://127.0.0.1:8788".to_string())
    );
    assert_eq!(
        normalize_voice_url("http://localhost:9000"),
        Some("http://localhost:9000".to_string())
    );
    assert_eq!(normalize_voice_url("https://127.0.0.1:8788"), None);
    assert_eq!(normalize_voice_url("http://10.0.0.5:8788"), None);
    assert_eq!(normalize_voice_url("http://127.0.0.1:80"), None);
    assert_eq!(normalize_voice_url("http://127.0.0.1:8788/path"), None);
    assert_eq!(normalize_voice_url("javascript:alert(1)"), None);
}
