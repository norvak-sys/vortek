//! `/v1/jarvis/ask` through the central routing policy. Cloud provider and
//! JARVIS child are local mocks; nothing leaves the machine.

use std::{
    convert::Infallible,
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    extract::State,
    http::{header, Method, Request, StatusCode},
    response::{sse::{Event, Sse}, IntoResponse, Response},
    routing::post,
    Json, Router,
};
use ferrum_gateway::{
    build_router_with_jarvis,
    config::{Config, ProviderSpec, RoutingConfig, RoutingMode},
    jarvis::{IdentityMode, JarvisBridge, JarvisChild, JarvisConfig},
    providers::mock::MockBehavior,
    voice_routing::VoiceRoutingConfig,
};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const CLOUD_MODEL: &str = "nvidia/voice-cloud-model";
const FAKE_KEY: &str = "nvapi-voice-test-fake-key";
const COMPLEX: &str = "Analysiere bitte den Unterschied zwischen zwei Sortierverfahren";

// ---------------------------------------------------------------- mock cloud

#[derive(Clone, Copy, PartialEq)]
enum Cloud {
    Answer,
    Fail,
    /// One delta, then the connection closes without any end marker.
    CutOff,
    /// One delta, then silence.
    Hang,
}

#[derive(Clone)]
struct CloudState {
    behavior: Arc<Mutex<Cloud>>,
    requests: Arc<Mutex<Vec<Value>>>,
    dropped: Arc<AtomicBool>,
}

struct DropFlag(Arc<AtomicBool>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn chunk(text: &str) -> Event {
    Event::default().data(
        json!({"id":"c","object":"chat.completion.chunk","model":CLOUD_MODEL,
               "choices":[{"index":0,"delta":{"content":text}}]})
        .to_string(),
    )
}

async fn cloud_handler(State(state): State<CloudState>, Json(body): Json<Value>) -> Response {
    state.requests.lock().unwrap().push(body);
    let behavior = *state.behavior.lock().unwrap();
    if behavior == Cloud::Fail {
        return (StatusCode::INTERNAL_SERVER_ERROR, "outage").into_response();
    }
    let flag = DropFlag(state.dropped.clone());
    Sse::new(async_stream::stream! {
        let _flag = flag;
        yield Ok::<_, Infallible>(chunk("Cloud "));
        if behavior == Cloud::CutOff {
            return;
        }
        if behavior == Cloud::Hang {
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                yield Ok(Event::default().comment("ping"));
            }
        }
        yield Ok(chunk("Antwort"));
        yield Ok(Event::default().data("[DONE]"));
    })
    .into_response()
}

// ---------------------------------------------------------------- fake child

#[derive(Default)]
struct Child {
    /// Behaves like a JARVIS without `remember`.
    legacy: AtomicBool,
    writes: Mutex<Vec<Value>>,
    lines: Mutex<Option<Sender<String>>>,
}

struct ChildHandle(Arc<Child>);

impl JarvisChild for ChildHandle {
    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let request: Value = serde_json::from_str(line).map_err(io::Error::other)?;
        self.0.writes.lock().unwrap().push(request.clone());
        let text = request["text"].as_str().unwrap_or("");
        let events = match request["op"].as_str().unwrap_or("") {
            "preview" => {
                let path = if text.contains("Erinnerung") { "personal_memory" } else { "local_model" };
                let allowed = !text.contains("intern");
                vec![("done", json!({"targetPath": path, "externalAllowed": allowed}))]
            }
            // A local turn that stays open.
            "ask" if text.contains("offen") => vec![("start", json!({"kind":"local_chat"}))],
            "ask" => vec![
                ("start", json!({"kind":"local_chat","provider":"llama.cpp","model":"local"})),
                ("delta", json!({"text":"Lokale Antwort"})),
                ("done", json!({"kind":"local_chat"})),
            ],
            "capabilities" if !self.0.legacy.load(Ordering::SeqCst) => {
                vec![("done", json!({"contextTurns": 1}))]
            }
            _ => vec![("done", json!({"protocol":"e01b-stdio/1","connected":true,"mode":"ECO","active":null,"state":"ready"}))],
        };
        if let Some(tx) = self.0.lines.lock().unwrap().as_ref() {
            for (event, data) in events {
                let _ = tx.send(json!({"id":request["id"],"event":event,"data":data}).to_string());
            }
        }
        Ok(())
    }

    fn kill(&mut self) {}
}

impl Child {
    fn ops(&self, op: &str) -> Vec<Value> {
        self.writes.lock().unwrap().iter().filter(|w| w["op"] == op).cloned().collect()
    }
}

// ---------------------------------------------------------------- harness

struct Setup {
    mode: RoutingMode,
    cloud_opt_in: bool,
    voice_opt_in: bool,
    identity: IdentityMode,
}

impl Default for Setup {
    fn default() -> Self {
        Self { mode: RoutingMode::Cloud, cloud_opt_in: true, voice_opt_in: true, identity: IdentityMode::Legacy }
    }
}

struct Harness {
    app: Router,
    child: Arc<Child>,
    cloud: CloudState,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn harness(setup: Setup) -> Harness {
    std::env::set_var("FERRUM_BRAIN_LAB", "5");
    let cloud = CloudState {
        behavior: Arc::new(Mutex::new(Cloud::Answer)),
        requests: Default::default(),
        dropped: Default::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let service = Router::new()
        .route("/v1/chat/completions", post(cloud_handler))
        .with_state(cloud.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, service).await;
    });
    let providers = vec![
        ProviderSpec::Mock {
            name: "local-mock".into(),
            model: "ferrum-qwen:4b".into(),
            behavior: MockBehavior::Success,
            delay: Duration::ZERO,
            timeout: None,
        },
        ProviderSpec::NvidiaNim {
            name: "nvidia-cloud".into(),
            base_url: format!("http://{address}/v1"),
            model: CLOUD_MODEL.into(),
            api_key: Some(FAKE_KEY.into()),
            requires_key: true,
            timeout: Duration::from_millis(1500),
            enable_thinking: None,
            max_tokens: None,
        },
    ];
    let mut config = Config::for_test("test-token", providers, 16_384, Duration::from_millis(1500));
    config.routing = RoutingConfig { mode: setup.mode, cloud_opt_in: setup.cloud_opt_in };
    config.voice_routing = VoiceRoutingConfig { cloud_opt_in: setup.voice_opt_in, ..Default::default() };
    config.jarvis = JarvisConfig {
        enabled: true,
        binary: Some(PathBuf::from("mock-jarvis")),
        personal: false,
        allow_fcc: false,
        identity_mode: setup.identity,
    };
    let child = Arc::new(Child::default());
    let spawned = child.clone();
    let bridge = JarvisBridge::with_spawner(
        config.jarvis.clone(),
        Arc::new(move || {
            let (tx, rx) = mpsc::channel::<String>();
            *spawned.lines.lock().unwrap() = Some(tx);
            Ok((Box::new(ChildHandle(spawned.clone())) as Box<dyn JarvisChild>, rx))
        }),
    );
    let app = build_router_with_jarvis(config, bridge).unwrap();
    Harness { app, child, cloud, server }
}

impl Harness {
    async fn send(&self, method: Method, uri: &str, body: Option<Value>) -> Response {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, "Bearer test-token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        self.app.clone().oneshot(request).await.unwrap()
    }

    async fn json(&self, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let response = self.send(method, uri, body).await;
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn ask(&self, text: &str) -> Vec<Value> {
        let response = self.send(Method::POST, "/v1/jarvis/ask", Some(json!({"text": text, "allow_cloud_context": true}))).await;
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        events(&String::from_utf8_lossy(&bytes))
    }

    fn cloud_requests(&self) -> Vec<Value> {
        self.cloud.requests.lock().unwrap().clone()
    }
}

fn events(body: &str) -> Vec<Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str(data.trim()).ok())
        .collect()
}

fn last<'a>(events: &'a [Value], kind: &str) -> &'a Value {
    &events.iter().rev().find(|e| e["type"] == kind).unwrap_or_else(|| panic!("no {kind}: {events:?}"))["data"]
}

fn assert_local(harness: &Harness, events: &[Value]) {
    assert_eq!(last(events, "assistant.done")["text"], "Lokale Antwort", "{events:?}");
    assert!(harness.cloud_requests().is_empty(), "nothing may leave the machine");
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn local_is_the_default_and_leaves_the_voice_path_untouched() {
    let h = harness(Setup { mode: RoutingMode::Local, cloud_opt_in: false, voice_opt_in: true, ..Default::default() }).await;
    let answer = h.ask(COMPLEX).await;
    assert_local(&h, &answer);
    assert!(h.child.ops("preview").is_empty());
    assert!(answer.iter().all(|e| e["data"].get("gatewayRouting").is_none()), "{answer:?}");
}

#[tokio::test]
async fn cloud_needs_both_opt_ins() {
    // The chat opt-in alone is not enough for the voice path. (Without
    // `[routing] cloud_opt_in` the gateway already refuses to start.)
    for mode in [RoutingMode::Hybrid, RoutingMode::Cloud] {
        let h = harness(Setup { mode, voice_opt_in: false, ..Default::default() }).await;
        let answer = h.ask(COMPLEX).await;
        assert_local(&h, &answer);
    }
}

#[tokio::test]
async fn hybrid_uses_the_central_policy_and_names_provider_model_and_reason() {
    let h = harness(Setup { mode: RoutingMode::Hybrid, ..Default::default() }).await;
    let simple = h.ask("Hallo").await;
    assert_local(&h, &simple);
    assert_eq!(last(&simple, "assistant.done")["gatewayRouting"]["reason"], "hybrid_simple_task_local");

    let answer = h.ask(COMPLEX).await;
    let done = last(&answer, "assistant.done");
    assert_eq!(done["text"], "Cloud Antwort");
    assert_eq!(done["provider"], "nvidia-cloud");
    assert_eq!(done["model"], CLOUD_MODEL);
    assert_eq!(done["routing"]["reason"], "hybrid_complex_task_cloud");
    assert_eq!(done["turnRef"]["turn"], answer[0]["data"]["turn"]);
    assert!(done["turnRef"]["jarvisInstanceId"].is_null());
    assert!(!answer.iter().any(|e| e.to_string().contains(FAKE_KEY)));
}

#[tokio::test]
async fn sensitive_system_and_child_owned_requests_stay_local() {
    let h = harness(Setup { mode: RoutingMode::Hybrid, ..Default::default() }).await;
    for (text, reason) in [
        ("Analysiere mein Passwort hunter2", "sensitive"),
        ("Analysiere wie warm meine CPU ist", "system"),
        ("Analysiere was in meiner Erinnerung steht", "voice_child_handles_locally"),
    ] {
        let answer = h.ask(text).await;
        assert_local(&h, &answer);
        let got = last(&answer, "assistant.done")["gatewayRouting"]["reason"].as_str().unwrap().to_string();
        assert!(got.contains(reason), "{text}: {got}");
    }
}

#[tokio::test]
async fn cloud_mode_refuses_uncleared_content_instead_of_answering_it() {
    let h = harness(Setup::default()).await;
    let answer = h.ask("Mein Passwort ist hunter2, merk es dir").await;
    let error = last(&answer, "assistant.error");
    assert_eq!(error["code"], "mode_blocked", "{answer:?}");
    assert_eq!(error["gatewayRouting"]["providerClass"], "none");
    assert_eq!(error["dispatched"], false);
    assert!(h.cloud_requests().is_empty() && h.child.ops("ask").is_empty());
    // Local functions are not cloud content.
    assert_local(&h, &h.ask("Wie warm ist meine CPU").await);
    assert_local(&h, &h.ask("Was steht in meiner Erinnerung").await);
}

#[tokio::test]
async fn strict_identity_and_a_user_selected_local_mode_block_cloud() {
    let h = harness(Setup { identity: IdentityMode::Strict, ..Default::default() }).await;
    let answer = h.ask(COMPLEX).await;
    assert_local(&h, &answer);

    let h = harness(Setup::default()).await;
    h.json(Method::POST, "/v1/jarvis/mode", Some(json!({"mode":"LOCAL"}))).await;
    let answer = h.ask(COMPLEX).await;
    assert_local(&h, &answer);
    h.json(Method::POST, "/v1/jarvis/mode", Some(json!({"mode":"HYBRID"}))).await;
    assert_eq!(last(&h.ask(COMPLEX).await, "assistant.done")["text"], "Cloud Antwort");
}

#[tokio::test]
async fn context_contains_only_earlier_cloud_exchanges() {
    let h = harness(Setup::default()).await;
    h.ask("Was steht in meiner Erinnerung").await; // local turn
    h.ask("Erste Frage an die Cloud").await;
    h.ask("Und das genauer").await;
    let sent = h.cloud_requests();
    let roles = |body: &Value| body["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(roles(&sent[0]), ["system", "user"], "local turns are never sent along");
    assert_eq!(roles(&sent[1]), ["system", "user", "assistant", "user"]);
    assert_eq!(sent[1]["messages"][1]["content"], "Erste Frage an die Cloud");
    assert!(!sent.iter().any(|b| b.to_string().contains("Erinnerung")));

    // A sensitive turn stays local and ends the chain.
    h.ask("Mein Passwort ist hunter2").await;
    h.ask("Und das genauer").await; // refers back, but the chain was ended
    let sent = h.cloud_requests();
    assert_eq!(roles(&sent[2]), ["system", "user"]);
    assert!(!sent[2].to_string().contains("hunter2"));
}

#[tokio::test]
async fn cancel_drops_the_upstream_stream_and_status_tracks_the_cloud_turn() {
    let h = harness(Setup::default()).await;
    *h.cloud.behavior.lock().unwrap() = Cloud::Hang;
    let response = h.send(Method::POST, "/v1/jarvis/ask", Some(json!({"text": COMPLEX, "allow_cloud_context": true}))).await;
    let mut body = response.into_body().into_data_stream();
    let mut seen = String::new();
    while !seen.contains("assistant.delta") {
        seen.push_str(&String::from_utf8_lossy(&body.next().await.unwrap().unwrap()));
    }
    let turn = events(&seen)[0]["data"]["turn"].as_u64().unwrap();

    let (_, status) = h.json(Method::GET, "/v1/jarvis/status", None).await;
    assert_eq!(status["data"]["fields"]["active"], turn, "{status}");
    // One voice turn at a time, local or cloud.
    let second = h.ask("Hallo").await;
    assert_eq!(last(&second, "assistant.error")["code"], "jarvis_busy", "{second:?}");
    // A wrong target does not touch the cloud turn.
    h.json(Method::POST, "/v1/jarvis/cancel", Some(json!({"target": turn + 100}))).await;
    assert!(!h.cloud.dropped.load(Ordering::SeqCst));

    let (code, cancel) = h.json(Method::POST, "/v1/jarvis/cancel", Some(json!({"target": turn}))).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(cancel["data"]["cleanup"]["outcome"], "cloud_stream_dropped");
    assert_eq!(cancel["data"]["cleanup"]["remoteEndVerified"], false);
    while let Some(part) = body.next().await {
        seen.push_str(&String::from_utf8_lossy(&part.unwrap()));
    }
    assert_eq!(last(&events(&seen), "assistant.error")["code"], "cancelled");
    assert!(wait(|| h.cloud.dropped.load(Ordering::SeqCst)).await, "upstream still open");
    let (_, status) = h.json(Method::GET, "/v1/jarvis/status", None).await;
    assert!(status["data"]["fields"]["active"].is_null(), "{status}");
}

#[tokio::test]
async fn a_vanished_client_closes_the_upstream_stream_and_frees_the_slot() {
    let h = harness(Setup::default()).await;
    *h.cloud.behavior.lock().unwrap() = Cloud::Hang;
    let response = h.send(Method::POST, "/v1/jarvis/ask", Some(json!({"text": COMPLEX, "allow_cloud_context": true}))).await;
    let mut body = response.into_body().into_data_stream();
    let mut seen = String::new();
    while !seen.contains("assistant.delta") {
        seen.push_str(&String::from_utf8_lossy(&body.next().await.unwrap().unwrap()));
    }
    drop(body);
    // Promptly: well before the 1.5 s request budget would end the stream anyway.
    let gone = Instant::now();
    assert!(wait(|| h.cloud.dropped.load(Ordering::SeqCst)).await);
    assert!(gone.elapsed() < Duration::from_millis(500), "{:?}", gone.elapsed());
    *h.cloud.behavior.lock().unwrap() = Cloud::Answer;
    assert_eq!(last(&h.ask(COMPLEX).await, "assistant.done")["text"], "Cloud Antwort");
}

#[tokio::test]
async fn cloud_failure_falls_back_in_hybrid_only_under_the_same_turn() {
    let h = harness(Setup { mode: RoutingMode::Hybrid, ..Default::default() }).await;
    *h.cloud.behavior.lock().unwrap() = Cloud::Fail;
    let answer = h.ask(COMPLEX).await;
    let done = last(&answer, "assistant.done");
    assert_eq!(done["text"], "Lokale Antwort");
    assert_eq!(done["gatewayRouting"]["reason"], "voice_cloud_failed_local_fallback");
    assert_eq!(done["turnRef"]["turn"], answer[0]["data"]["turn"], "cancel target must stay valid");
    assert_eq!(h.child.ops("ask")[0]["id"], answer[0]["data"]["turn"]);

    let h = harness(Setup::default()).await; // CLOUD: no local fallback
    *h.cloud.behavior.lock().unwrap() = Cloud::Fail;
    let answer = h.ask(COMPLEX).await;
    assert_eq!(last(&answer, "assistant.error")["code"], "all_providers_failed");
    assert!(h.child.ops("ask").is_empty());
}

#[tokio::test]
async fn a_stall_after_the_first_words_is_an_error_not_a_second_answer() {
    let h = harness(Setup { mode: RoutingMode::Hybrid, ..Default::default() }).await;
    *h.cloud.behavior.lock().unwrap() = Cloud::Hang;
    let answer = h.ask(COMPLEX).await; // request budget ends the stream
    assert!(answer.iter().any(|e| e["type"] == "assistant.delta"));
    assert_eq!(last(&answer, "assistant.error")["code"], "all_providers_failed");
    assert!(h.child.ops("ask").is_empty());
    assert!(wait(|| h.cloud.dropped.load(Ordering::SeqCst)).await);
}

#[tokio::test]
async fn an_open_local_turn_is_not_joined_by_a_cloud_turn() {
    let h = harness(Setup { mode: RoutingMode::Hybrid, ..Default::default() }).await;
    let response = h.send(Method::POST, "/v1/jarvis/ask", Some(json!({"text":"offen"}))).await;
    let mut body = response.into_body().into_data_stream();
    body.next().await.unwrap().unwrap();
    // The mock child would answer a preview; the gateway must not even ask.
    let _second = h.ask(COMPLEX).await;
    assert!(h.cloud_requests().is_empty(), "cloud turn beside a local turn");
    assert_eq!(h.child.ops("preview").len(), 1, "no preview beside an open turn");
    let (_, status) = h.json(Method::GET, "/v1/status", None).await;
    assert_eq!(status["last_route"]["reason"], "voice_local_turn_active", "{status}");
    assert_eq!(status["last_route"]["path"], "voice", "{status}");
}

#[tokio::test]
async fn the_childs_own_privacy_filter_can_veto_the_cloud() {
    let h = harness(Setup::default()).await;
    let answer = h.ask("Fasse das interne Thema zusammen").await;
    assert_eq!(last(&answer, "assistant.error")["code"], "mode_blocked");
    assert!(h.cloud_requests().is_empty());

    let h = harness(Setup { mode: RoutingMode::Hybrid, ..Default::default() }).await;
    let answer = h.ask("Analysiere das interne Thema").await;
    assert_local(&h, &answer);
    assert_eq!(last(&answer, "assistant.done")["gatewayRouting"]["reason"], "voice_child_privacy_local_only");
}

#[tokio::test]
async fn the_local_chat_route_never_reaches_the_cloud() {
    let h = harness(Setup::default()).await; // CLOUD mode, fully opted in
    let body = json!({"messages":[{"role":"user","content": COMPLEX}]});
    let body_with_consent = json!({"messages": body["messages"], "allow_cloud_context": true});
    let (status, answer) = h.json(Method::POST, "/v1/local/chat/completions", Some(body_with_consent.clone())).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["ferrum"]["provider_class"], "local", "{answer}");
    assert!(h.cloud_requests().is_empty());
    // The shared route still follows the configured policy.
    let (_, answer) = h.json(Method::POST, "/v1/chat/completions", Some(body)).await;
    assert!(h.cloud_requests().is_empty(), "no consent, no transfer: {answer}");
    let (_, answer) = h.json(Method::POST, "/v1/chat/completions", Some(body_with_consent)).await;
    assert_eq!(h.cloud_requests().len(), 1, "{answer}");
}

#[tokio::test]
async fn speech_without_data_consent_never_reaches_the_cloud() {
    for mode in [RoutingMode::Hybrid, RoutingMode::Cloud] {
        let h = harness(Setup { mode, ..Default::default() }).await; // both opt-ins set
        let response = h.send(Method::POST, "/v1/jarvis/ask", Some(json!({"text": COMPLEX}))).await;
        let answer = String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        assert!(h.cloud_requests().is_empty(), "{mode:?}: {answer}");
        let (_, status) = h.json(Method::GET, "/v1/status", None).await;
        let (reason, class) = match mode {
            RoutingMode::Hybrid => ("hybrid_context_sharing_required_local", "local"),
            _ => ("cloud_context_sharing_required", "none"),
        };
        assert_eq!(status["last_route"]["reason"], reason, "{status}");
        assert_eq!(status["last_route"]["provider_class"], class, "{status}");
        assert_eq!(status["voice"]["cloud_opt_in"], true, "{status}");
    }
}

async fn ask_without_consent_field(h: &Harness, text: &str) -> Value {
    let response = h.send(Method::POST, "/v1/jarvis/ask", Some(json!({"text": text}))).await;
    response.into_body().collect().await.unwrap();
    h.json(Method::GET, "/v1/status", None).await.1
}

async fn session(h: &Harness, body: Value) -> (StatusCode, Value) {
    h.json(Method::POST, "/v1/voice/session", Some(body)).await
}

#[tokio::test]
async fn session_consent_grants_and_revokes_for_the_next_turn() {
    let h = harness(Setup { mode: RoutingMode::Hybrid, ..Default::default() }).await;
    let (_, view) = session(&h, json!({"cloud_consent": true})).await;
    assert_eq!(view["cloud_consent"], "granted", "{view}");
    let status = ask_without_consent_field(&h, COMPLEX).await;
    assert_eq!(status["last_route"]["provider_class"], "cloud", "{status}");
    assert_eq!(h.cloud_requests().len(), 1);

    session(&h, json!({"cloud_consent": false})).await;
    // A revocation outranks a request that still claims consent.
    h.ask(COMPLEX).await;
    let (_, status) = h.json(Method::GET, "/v1/status", None).await;
    assert_eq!(status["last_route"]["reason"], "hybrid_context_sharing_required_local", "{status}");
    let (_, chat) = h.json(Method::POST, "/v1/chat/completions", Some(json!({
        "messages": [{"role":"user","content": COMPLEX}], "allow_cloud_context": true}))).await;
    assert_eq!(h.cloud_requests().len(), 1, "revoked session, API included: {chat}");
}

#[tokio::test]
async fn a_new_grant_does_not_resend_what_was_shared_before_the_revocation() {
    let h = harness(Setup { mode: RoutingMode::Hybrid, ..Default::default() }).await;
    h.ask(COMPLEX).await;
    session(&h, json!({"cloud_consent": false})).await;
    session(&h, json!({"cloud_consent": true})).await;
    h.ask("Analysiere das genauer").await;
    let requests = h.cloud_requests();
    assert_eq!(roles(requests.last().unwrap()), ["system", "user"]);
}

#[tokio::test]
async fn the_session_mode_is_the_one_every_voice_turn_is_planned_in() {
    let h = harness(Setup { mode: RoutingMode::Hybrid, ..Default::default() }).await;
    session(&h, json!({"mode": "local", "cloud_consent": true})).await;
    let status = ask_without_consent_field(&h, COMPLEX).await;
    assert!(h.cloud_requests().is_empty(), "{status}");
    assert_eq!(status["voice"]["mode"], "local", "{status}");
    session(&h, json!({"mode": "cloud"})).await;
    let status = ask_without_consent_field(&h, "Nenne eine Farbe").await;
    assert_eq!(status["last_route"]["mode"], "cloud", "{status}");
    assert_eq!(h.cloud_requests().len(), 1, "{status}");
    for bad in [json!({"mode": "turbo"}), json!({"cloud_consent": "yes"}), json!({"persist": true})] {
        let (code, _) = session(&h, bad.clone()).await;
        assert!(code.is_client_error(), "{bad}");
    }
}

#[tokio::test]
async fn a_fresh_session_has_no_consent() {
    let h = harness(Setup::default()).await;
    let (_, status) = h.json(Method::GET, "/v1/status", None).await;
    assert_eq!(status["voice"]["cloud_consent"], "per_request", "{status}");
}

#[tokio::test]
async fn the_status_surface_shows_the_outcome_of_a_voice_cloud_turn() {
    let h = harness(Setup { mode: RoutingMode::Hybrid, ..Default::default() }).await;
    h.ask(COMPLEX).await;
    let (_, status) = h.json(Method::GET, "/v1/status", None).await;
    let route = &status["last_route"];
    assert_eq!((&route["path"], &route["provider_class"], &route["outcome"]),
               (&json!("voice"), &json!("cloud"), &json!("ok")), "{status}");
    assert!(!status.to_string().contains("Analysiere"), "status never carries content");
}

fn roles(body: &Value) -> Vec<String> {
    body["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap().to_string()).collect()
}

#[tokio::test]
async fn routing_follows_the_turn_not_the_conversation() {
    let h = harness(Setup { mode: RoutingMode::Hybrid, ..Default::default() }).await;
    let reason = |events: &[Value]| {
        last(events, "assistant.done")["gatewayRouting"]["reason"].as_str().unwrap().to_string()
    };
    assert_eq!(reason(&h.ask(COMPLEX).await), "hybrid_complex_task_cloud");
    // A plain follow-up to a demanding cloud turn is local.
    assert_eq!(reason(&h.ask("Und warum?").await), "hybrid_followup_local");
    // Asking for depth goes back, with the released exchange and nothing local.
    assert_eq!(reason(&h.ask("Analysiere das genauer").await), "hybrid_complex_task_cloud");
    let sent = h.cloud_requests().last().unwrap().clone();
    assert_eq!(roles(&sent), ["system", "user", "assistant", "user"]);
    assert!(!sent.to_string().contains("warum") && !sent.to_string().contains("Lokale Antwort"));
    // An independent demanding topic takes no history with it.
    assert_eq!(reason(&h.ask("Vergleiche zwei Datenbanken fuer mich").await), "hybrid_complex_task_cloud");
    assert_eq!(roles(h.cloud_requests().last().unwrap()), ["system", "user"]);
    // An independent simple topic is local and ends the chain.
    assert_eq!(reason(&h.ask("Nenne mir bitte eine schoene Farbe").await), "hybrid_simple_task_local");
    h.ask("Analysiere das genauer").await;
    assert_eq!(roles(h.cloud_requests().last().unwrap()), ["system", "user"]);
}

#[tokio::test]
async fn an_unfinished_cloud_stream_is_not_an_answer() {
    let h = harness(Setup { mode: RoutingMode::Hybrid, ..Default::default() }).await;
    *h.cloud.behavior.lock().unwrap() = Cloud::CutOff;
    let answer = h.ask(COMPLEX).await;
    assert_eq!(last(&answer, "assistant.error")["code"], "all_providers_failed", "{answer:?}");
    assert!(h.child.ops("remember").is_empty());
    *h.cloud.behavior.lock().unwrap() = Cloud::Answer;
    h.ask("Analysiere das genauer").await;
    assert_eq!(roles(h.cloud_requests().last().unwrap()), ["system", "user"]);
}

#[tokio::test]
async fn a_follow_up_the_child_cannot_know_about_stays_with_the_cloud() {
    let h = harness(Setup { mode: RoutingMode::Hybrid, ..Default::default() }).await;
    h.child.legacy.store(true, Ordering::SeqCst);
    h.ask(COMPLEX).await;
    let answer = h.ask("Und warum?").await;
    let done = last(&answer, "assistant.done");
    assert_eq!(done["routing"]["reason"], "hybrid_context_only_in_cloud", "{answer:?}");
}

async fn wait(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    true
}
