// Integration tests for the HTTP brain adapters against local mock servers.
// No external network, no real tokens.

use axum::extract::Json;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::Router;
use ferrum_voice::providers::brain_http::{GatewayChatBrainAdapter, JarvisBrainAdapter};
use ferrum_voice::providers::{BrainAdapter, BrainChunk, BrainRequest};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

const TOKEN: &str = "test-token-0123456789";

async fn spawn_mock(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    tokio::spawn(async move {
        axum::serve(listener, router).await.expect("mock server");
    });
    format!("http://{addr}")
}

fn collect_chunks(rx: &mut mpsc::Receiver<BrainChunk>) -> (String, bool, Option<Value>, Vec<String>) {
    let mut text = String::new();
    let mut done = false;
    let mut meta = None;
    let mut errors = Vec::new();
    while let Ok(chunk) = rx.try_recv() {
        match chunk {
            BrainChunk::Delta(delta) => text.push_str(&delta),
            BrainChunk::Done { meta: m } => {
                done = true;
                meta = m;
            }
            BrainChunk::Error(err) => errors.push(err.code),
        }
    }
    (text, done, meta, errors)
}

#[tokio::test]
async fn jarvis_adapter_streams_deltas_and_maps_errors() {
    let calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let jarvis_calls = calls.clone();
    let jarvis = move |headers: HeaderMap, Json(body): Json<Value>| {
        let calls = jarvis_calls.clone();
        async move {
            calls.lock().unwrap().push(json!({
                "auth": headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or(""),
                "accept": headers.get("accept").and_then(|v| v.to_str().ok()).unwrap_or(""),
                "body": body.clone(),
            }));
            let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("");
            if text == "busy" {
                return (StatusCode::CONFLICT, "jarvis besetzt").into_response();
            }
            let sse = [
                "event: assistant.state\ndata: {\"proto\":\"ferrum.integration.v1\",\"type\":\"assistant.state\",\"data\":{\"state\":\"thinking\"}}\n\n",
                "event: assistant.delta\ndata: {\"proto\":\"ferrum.integration.v1\",\"type\":\"assistant.delta\",\"data\":{\"text\":\"Hallo \"}}\n\n",
                "event: assistant.delta\ndata: {\"proto\":\"ferrum.integration.v1\",\"type\":\"assistant.delta\",\"data\":{\"text\":\"Welt.\"}}\n\n",
                "event: assistant.done\ndata: {\"proto\":\"ferrum.integration.v1\",\"type\":\"assistant.done\",\"data\":{\"text\":\"\",\"kind\":\"answer\",\"trusted\":true,\"source\":\"jarvis\",\"mode\":\"LOCAL\"}}\n\n",
            ]
            .concat();
            (StatusCode::OK, [(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
        }
    };
    let base = spawn_mock(Router::new().route("/v1/jarvis/ask", post(jarvis))).await;

    let adapter = JarvisBrainAdapter::new(&base, TOKEN.to_string(), 5000).expect("adapter");
    assert_eq!(adapter.info().provider, "ferrum-jarvis");
    assert_eq!(adapter.info().mock, false);

    let (tx, mut rx) = mpsc::channel(16);
    let request = BrainRequest {
        text: "Status bitte".to_string(),
        turn_id: "turn-1".to_string(),
        language: "de".to_string(),
        history: Vec::new(),
    };
    tokio::time::timeout(Duration::from_secs(5), adapter.respond(request, tx))
        .await
        .expect("timeout")
        .expect("respond ok");
    let (text, done, meta, errors) = collect_chunks(&mut rx);
    assert_eq!(text, "Hallo Welt.");
    assert!(done, "Done-Chunk fehlt");
    assert!(meta.is_some());
    assert!(errors.is_empty());

    {
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0]["auth"], format!("Bearer {TOKEN}"));
        assert_eq!(recorded[0]["accept"], "text/event-stream");
        assert_eq!(recorded[0]["body"]["text"], "Status bitte");
        assert_eq!(recorded[0]["body"]["requestId"], "turn-1");
        assert_eq!(recorded[0]["body"]["stream"], true);
    }

    // 409 from the gateway maps to the retryable jarvis_busy error code.
    let (tx, _rx) = mpsc::channel(4);
    let err = adapter
        .respond(
            BrainRequest { text: "busy".to_string(), turn_id: "turn-2".to_string(), language: "de".to_string(), history: Vec::new() },
            tx,
        )
        .await
        .expect_err("409 must fail");
    assert_eq!(err.code, "jarvis_busy");
    assert!(err.retryable);
    assert_eq!(calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn gateway_chat_adapter_streams_openai_compatible_sse() {
    let calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let chat_calls = calls.clone();
    let chat = move |headers: HeaderMap, Json(body): Json<Value>| {
        let calls = chat_calls.clone();
        async move {
            calls.lock().unwrap().push(json!({
                "auth": headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or(""),
                "body": body,
            }));
            let sse = [
                "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Status \"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"in Ordnung.\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ]
            .concat();
            (StatusCode::OK, [(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
        }
    };
    let base = spawn_mock(Router::new().route("/v1/chat/completions", post(chat))).await;

    let adapter = GatewayChatBrainAdapter::new(
        &base,
        TOKEN.to_string(),
        "ferrum-mock-1".to_string(),
        "Antworte kurz.".to_string(),
        5000,
    )
    .expect("adapter");
    assert_eq!(adapter.info().provider, "evolution-gateway");
    assert_eq!(adapter.info().mock, false);

    let (tx, mut rx) = mpsc::channel(16);
    let request = BrainRequest {
        text: "Wie geht es?".to_string(),
        turn_id: "turn-3".to_string(),
        language: "de".to_string(),
        history: Vec::new(),
    };
    tokio::time::timeout(Duration::from_secs(5), adapter.respond(request, tx))
        .await
        .expect("timeout")
        .expect("respond ok");
    let (text, done, meta, errors) = collect_chunks(&mut rx);
    assert_eq!(text, "Status in Ordnung.");
    assert!(done);
    assert_eq!(meta.unwrap()["provider"], "gateway");
    assert!(errors.is_empty());

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["auth"], format!("Bearer {TOKEN}"));
    assert_eq!(recorded[0]["body"]["model"], "ferrum-mock-1");
    assert_eq!(recorded[0]["body"]["stream"], true);
    assert_eq!(recorded[0]["body"]["messages"][0]["role"], "system");
    assert_eq!(recorded[0]["body"]["messages"][0]["content"], "Antworte kurz.");
    assert_eq!(recorded[0]["body"]["messages"][1]["content"], "Wie geht es?");
}
