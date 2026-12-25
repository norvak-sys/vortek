//! V06C-EARLY: automated Ollama stability tests against a fake local server.
//!
//! The fake server simulates a hung Ollama runner (no headers, stalled NDJSON
//! stream). No real Ollama, no GPU load, no model or provider switch is used.

use ferrum_voice::providers::brain_http::OllamaBrainAdapter;
use ferrum_voice::providers::{BrainAdapter, BrainChunk, BrainRequest};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Copy)]
enum Mode {
    /// Accept and read the request, then never send response headers.
    HangBeforeHeaders,
    /// Send HTTP headers + one content delta, then stall the NDJSON stream.
    StallMidStream,
    /// First connection hangs, all later connections answer normally.
    HangOnceThenRecover,
}

struct FakeOllama {
    base: String,
    connections: Arc<AtomicUsize>,
}

async fn read_http_request(stream: &mut TcpStream) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Ok(Ok(n)) = tokio::time::timeout(Duration::from_millis(200), stream.read(&mut tmp)).await {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
            let content_length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let body_have = buf.len().saturating_sub(pos + 4);
            if body_have >= content_length {
                break;
            }
        }
        if Instant::now() >= deadline {
            break;
        }
    }
}

async fn write_chunk(stream: &mut TcpStream, line: &str) -> std::io::Result<()> {
    let bytes = line.as_bytes();
    stream.write_all(format!("{:x}\r\n", bytes.len()).as_bytes()).await?;
    stream.write_all(bytes).await?;
    stream.write_all(b"\r\n").await?;
    stream.flush().await
}

async fn write_normal_answer(stream: &mut TcpStream) {
    let _ = stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        )
        .await;
    let _ = write_chunk(stream, "{\"message\":{\"role\":\"assistant\",\"content\":\"Hallo \"},\"done\":false}\n").await;
    let _ = write_chunk(stream, "{\"message\":{\"role\":\"assistant\",\"content\":\"Welt\"},\"done\":false}\n").await;
    let _ = write_chunk(stream, "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true}\n").await;
    let _ = stream.write_all(b"0\r\n\r\n").await;
    let _ = stream.flush().await;
}

async fn spawn_fake(mode: Mode) -> FakeOllama {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let counter = connections.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { break };
            let idx = counter.fetch_add(1, Ordering::SeqCst) + 1;
            tokio::spawn(async move {
                read_http_request(&mut stream).await;
                match mode {
                    Mode::HangBeforeHeaders => {
                        // Simulates a hung Ollama runner: connection stays open, no bytes.
                        tokio::time::sleep(Duration::from_secs(20)).await;
                    }
                    Mode::StallMidStream => {
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        let _ = write_chunk(&mut stream, "{\"message\":{\"role\":\"assistant\",\"content\":\"Hallo \"},\"done\":false}\n").await;
                        // Runner stalls after the first delta.
                        tokio::time::sleep(Duration::from_secs(20)).await;
                    }
                    Mode::HangOnceThenRecover => {
                        if idx == 1 {
                            tokio::time::sleep(Duration::from_secs(20)).await;
                        } else {
                            write_normal_answer(&mut stream).await;
                        }
                    }
                }
                let _ = stream.shutdown().await;
            });
        }
    });
    FakeOllama { base: format!("http://{addr}"), connections }
}

fn brain_request(text: &str) -> BrainRequest {
    BrainRequest {
        text: text.to_string(),
        turn_id: "t-test".to_string(),
        language: "de".to_string(),
        history: Vec::new(),
    }
}

async fn collect(rx: &mut tokio::sync::mpsc::Receiver<BrainChunk>) -> Vec<BrainChunk> {
    let mut out = Vec::new();
    while let Ok(chunk) = rx.try_recv() {
        out.push(chunk);
    }
    out
}

#[tokio::test]
async fn ollama_hung_before_headers_ends_in_bounded_timeout_and_keeps_model() {
    let fake = spawn_fake(Mode::HangBeforeHeaders).await;
    let adapter = OllamaBrainAdapter::new(&fake.base, "qwen-test:4b".to_string(), "system".to_string(), 1000).unwrap();
    let info_before = adapter.info();
    assert_eq!(info_before.provider, "ollama");
    assert_eq!(info_before.model.as_deref(), Some("qwen-test:4b"));

    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let started = Instant::now();
    let result = adapter.respond(brain_request("Status bitte"), tx).await;
    let elapsed = started.elapsed();
    let err = result.expect_err("hung runner must fail");
    assert_eq!(err.code, "brain_timeout", "err={err:?}");
    assert!(err.retryable);
    assert!(err.message.contains("kein Modell- oder Providerwechsel"));
    assert!(elapsed >= Duration::from_millis(700) && elapsed < Duration::from_secs(4), "elapsed={elapsed:?}");
    assert!(collect(&mut rx).await.is_empty());
    assert!(fake.connections.load(Ordering::SeqCst) >= 1);
    // Provider, model and mock flag never change automatically.
    let info_after = adapter.info();
    assert_eq!(info_after.id, info_before.id);
    assert_eq!(info_after.provider, info_before.provider);
    assert_eq!(info_after.model, info_before.model);
    assert!(!info_after.mock);
}

#[tokio::test]
async fn ollama_stream_stall_after_delta_ends_with_timeout_and_no_done() {
    let fake = spawn_fake(Mode::StallMidStream).await;
    let adapter = OllamaBrainAdapter::new(&fake.base, "qwen-test:4b".to_string(), "system".to_string(), 1200).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let started = Instant::now();
    let result = adapter.respond(brain_request("Erzähl was"), tx).await;
    let elapsed = started.elapsed();
    let err = result.expect_err("stalled stream must time out");
    assert_eq!(err.code, "brain_timeout", "err={err:?}");
    assert!(err.retryable);
    assert!(err.message.contains("kontrolliert beendet"));
    assert!(elapsed < Duration::from_secs(5), "elapsed={elapsed:?}");
    let chunks = collect(&mut rx).await;
    assert!(
        chunks.iter().any(|c| matches!(c, BrainChunk::Delta(t) if t == "Hallo ")),
        "partial delta missing: {chunks:?}"
    );
    assert!(
        !chunks.iter().any(|c| matches!(c, BrainChunk::Done { .. })),
        "stalled stream must not report Done: {chunks:?}"
    );
    // The adapter returns the timeout to the caller (the engine emits voice.error).
    assert!(!chunks.iter().any(|c| matches!(c, BrainChunk::Error(_))));
}

#[tokio::test]
async fn ollama_controlled_abort_then_next_request_recovers_with_same_model() {
    let fake = spawn_fake(Mode::HangOnceThenRecover).await;
    let adapter = Arc::new(
        OllamaBrainAdapter::new(&fake.base, "qwen-test:4b".to_string(), "system".to_string(), 15_000).unwrap(),
    );
    let info_before = adapter.info();

    // First request hangs on the fake runner; the caller aborts the task
    // (controlled turn cancel, like a barge-in / stop) instead of waiting 15 s.
    let (tx1, mut rx1) = tokio::sync::mpsc::channel(16);
    let adapter1 = adapter.clone();
    let task = tokio::spawn(async move { adapter1.respond(brain_request("haengt"), tx1).await });
    let wait_conn = Instant::now() + Duration::from_secs(2);
    while fake.connections.load(Ordering::SeqCst) == 0 && Instant::now() < wait_conn {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fake.connections.load(Ordering::SeqCst), 1);
    let abort_started = Instant::now();
    task.abort();
    let _ = task.await;
    assert!(abort_started.elapsed() < Duration::from_secs(1), "abort must be prompt");
    drop(rx1.try_recv());

    // Recovery: the next request on the same adapter gets a normal answer.
    let (tx2, mut rx2) = tokio::sync::mpsc::channel(16);
    let result = tokio::time::timeout(Duration::from_secs(5), adapter.respond(brain_request("weiter"), tx2))
        .await
        .expect("next request must not hang");
    assert!(result.is_ok(), "recovery failed: {result:?}");
    let chunks = collect(&mut rx2).await;
    let text: String = chunks
        .iter()
        .filter_map(|c| match c {
            BrainChunk::Delta(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Hallo Welt");
    assert!(chunks.iter().any(|c| matches!(c, BrainChunk::Done { .. })));
    assert!(fake.connections.load(Ordering::SeqCst) >= 2);
    // No automatic model/provider switch after a hang + abort.
    let info_after = adapter.info();
    assert_eq!(info_after.id, info_before.id);
    assert_eq!(info_after.provider, info_before.provider);
    assert_eq!(info_after.model, info_before.model);
    assert!(!info_after.mock);
}
