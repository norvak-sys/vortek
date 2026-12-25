//! Rust client for the persistent Pocket TTS 6L CPU streaming sidecar
//! (`sidecars/pocket_tts_worker.py`).
//!
//! The model stays warm in one process across all requests. Audio frames are
//! streamed as binary frames (magic `FVB1`) or, for the A/B IPC comparison, as
//! JSON lines with Base64 PCM. A bounded per-stream channel gives backpressure
//! from the audio consumer to the Python worker.

use crate::error::{VoiceError, VoiceResult};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, Mutex as AsyncMutex};

pub const POCKET_MAGIC: &[u8; 4] = b"FVB1";
pub const POCKET_HEADER_LEN: usize = 17;
pub const POCKET_KIND_EVENT: u8 = 1;
pub const POCKET_KIND_PCM: u8 = 2;

#[derive(Debug, Clone)]
pub struct PocketWorkerOptions {
    pub python: String,
    pub script: PathBuf,
    /// "binary" (default) or "json" for the IPC comparison.
    pub protocol: String,
    pub voice: String,
    pub language: String,
    pub prewarm: bool,
}

#[derive(Debug, Clone)]
pub enum PocketEvent {
    Hello(Value),
    Start {
        stream_id: u32,
        sample_rate: u32,
        voice: String,
    },
    Audio {
        stream_id: u32,
        seq: u32,
        samples: Vec<f32>,
    },
    Done {
        stream_id: u32,
        chunks: u32,
        total_samples: u64,
        duration_ms: f64,
        synth_ms: f64,
        rtf: f64,
        cancelled: bool,
        first_frame_ms: Option<f64>,
    },
    Error {
        stream_id: u32,
        code: String,
        message: String,
    },
    VoiceSet {
        voice: String,
        load_ms: f64,
    },
    Unloaded,
    Pong,
    Bye,
    CancelAck {
        stream_id: u32,
        hit: bool,
    },
}

pub fn encode_pocket_frame(kind: u8, stream_id: u32, seq: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(POCKET_HEADER_LEN + payload.len());
    out.extend_from_slice(POCKET_MAGIC);
    out.push(kind);
    out.extend_from_slice(&stream_id.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn decode_pocket_header(header: &[u8; POCKET_HEADER_LEN]) -> Option<(u8, u32, u32, usize)> {
    if &header[0..4] != POCKET_MAGIC {
        return None;
    }
    let kind = header[4];
    let stream_id = u32::from_le_bytes([header[5], header[6], header[7], header[8]]);
    let seq = u32::from_le_bytes([header[9], header[10], header[11], header[12]]);
    let len = u32::from_le_bytes([header[13], header[14], header[15], header[16]]) as usize;
    Some((kind, stream_id, seq, len))
}

pub fn decode_pcm_i16_le(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
        .collect()
}

pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            b'\n' | b'\r' | b' ' => continue,
            _ => return None,
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

fn event_from_json(value: &Value) -> Option<PocketEvent> {
    let stage = value.get("stage").and_then(|v| v.as_str()).unwrap_or("");
    let sid = value.get("stream_id").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let f = |key: &str| value.get(key).and_then(|v| v.as_f64());
    let s = |key: &str| value.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string();
    match stage {
        "hello" => Some(PocketEvent::Hello(value.clone())),
        "start" => Some(PocketEvent::Start {
            stream_id: sid,
            sample_rate: value
                .get("sample_rate")
                .and_then(|v| v.as_u64())
                .unwrap_or(24000) as u32,
            voice: s("voice"),
        }),
        "end" | "cancelled" => Some(PocketEvent::Done {
            stream_id: sid,
            chunks: value.get("chunks").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            total_samples: value.get("total_samples").and_then(|v| v.as_u64()).unwrap_or(0),
            duration_ms: f("duration_ms").unwrap_or(0.0),
            synth_ms: f("synth_ms").unwrap_or(0.0),
            rtf: f("rtf").unwrap_or(0.0),
            cancelled: stage == "cancelled",
            first_frame_ms: f("first_frame_ms"),
        }),
        "error" => Some(PocketEvent::Error {
            stream_id: sid,
            code: s("code"),
            message: s("message"),
        }),
        "voice_set" => Some(PocketEvent::VoiceSet {
            voice: s("voice"),
            load_ms: f("load_ms").unwrap_or(0.0),
        }),
        "unloaded" => Some(PocketEvent::Unloaded),
        "pong" => Some(PocketEvent::Pong),
        "bye" => Some(PocketEvent::Bye),
        "cancel_ack" => Some(PocketEvent::CancelAck {
            stream_id: sid,
            hit: value.get("hit").and_then(|v| v.as_bool()).unwrap_or(false),
        }),
        _ => None,
    }
}

struct WorkerProcess {
    stdin_tx: mpsc::UnboundedSender<String>,
    child: Mutex<Option<Child>>,
    streams: Arc<Mutex<HashMap<u32, mpsc::Sender<PocketEvent>>>>,
    control_rx: AsyncMutex<mpsc::UnboundedReceiver<PocketEvent>>,
    alive: Arc<AtomicBool>,
    next_stream: AtomicU32,
}

impl WorkerProcess {
    fn send_line(&self, line: String) {
        let _ = self.stdin_tx.send(line);
    }

    fn cancel_stream(&self, stream_id: u32) {
        if let Ok(mut map) = self.streams.lock() {
            map.remove(&stream_id);
        }
        self.send_line(json!({ "op": "cancel", "stream_id": stream_id }).to_string());
    }

    fn kill(&self) {
        self.alive.store(false, Ordering::SeqCst);
        if let Ok(mut guard) = self.child.lock() {
            if let Some(child) = guard.as_mut() {
                let _ = child.start_kill();
            }
        }
    }
}

pub struct PocketWorker {
    opts: PocketWorkerOptions,
    inner: AsyncMutex<Option<Arc<WorkerProcess>>>,
    hello: Mutex<Value>,
    last_error: Mutex<Option<String>>,
    restarts: AtomicU64,
    spawn_ms: Mutex<f64>,
}

pub struct PocketStream {
    pub stream_id: u32,
    pub rx: mpsc::Receiver<PocketEvent>,
    process: Arc<WorkerProcess>,
    completed: bool,
}

impl PocketStream {
    pub fn mark_completed(&mut self) {
        self.completed = true;
    }

    pub fn cancel(&mut self) {
        self.process.cancel_stream(self.stream_id);
        self.completed = true;
    }
}

impl Drop for PocketStream {
    fn drop(&mut self) {
        if !self.completed {
            self.process.cancel_stream(self.stream_id);
        }
    }
}

impl PocketWorker {
    pub async fn spawn(opts: PocketWorkerOptions) -> VoiceResult<Arc<Self>> {
        if !opts.script.is_file() {
            return Err(VoiceError::config(format!(
                "Pocket-TTS-Sidecar fehlt: {}",
                opts.script.display()
            )));
        }
        let worker = Arc::new(Self {
            opts,
            inner: AsyncMutex::new(None),
            hello: Mutex::new(Value::Null),
            last_error: Mutex::new(None),
            restarts: AtomicU64::new(0),
            spawn_ms: Mutex::new(0.0),
        });
        // First spawn failure is reported directly to the caller.
        let process = worker.spawn_process().await?;
        *worker.inner.lock().await = Some(process);
        Ok(worker)
    }

    async fn spawn_process(&self) -> VoiceResult<Arc<WorkerProcess>> {
        let opts = &self.opts;
        let protocol = if opts.protocol.eq_ignore_ascii_case("json") {
            "json"
        } else {
            "binary"
        };
        let t0 = Instant::now();
        let mut cmd = Command::new(&opts.python);
        cmd.arg(&opts.script)
            .arg("--protocol")
            .arg(protocol)
            .arg("--prewarm-voice")
            .arg(&opts.voice)
            .arg("--language")
            .arg(&opts.language)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| {
            VoiceError::provider(
                "pocket_worker",
                format!(
                    "Pocket-TTS-Sidecar konnte nicht starten ({}): {e}",
                    opts.python
                ),
            )
        })?;
        let mut stdin: ChildStdin = child
            .stdin
            .take()
            .ok_or_else(|| VoiceError::provider("pocket_worker", "Pocket-stdin fehlt"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| VoiceError::provider("pocket_worker", "Pocket-stdout fehlt"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| VoiceError::provider("pocket_worker", "Pocket-stderr fehlt"))?;

        let streams: Arc<Mutex<HashMap<u32, mpsc::Sender<PocketEvent>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
        let (control_tx, mut control_rx) = mpsc::unbounded_channel::<PocketEvent>();

        tokio::spawn(async move {
            while let Some(line) = stdin_rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.write_all(b"\n").await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let tail_clone = stderr_tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut tail = tail_clone.lock().unwrap();
                tail.push_back(line);
                while tail.len() > 40 {
                    tail.pop_front();
                }
            }
        });

        let streams_reader = streams.clone();
        let alive_reader = alive.clone();
        let control_reader = control_tx.clone();
        if protocol == "binary" {
            tokio::spawn(async move {
                let mut out = stdout;
                let mut header = [0u8; POCKET_HEADER_LEN];
                loop {
                    if out.read_exact(&mut header).await.is_err() {
                        break;
                    }
                    let Some((kind, stream_id, seq, len)) = decode_pocket_header(&header) else {
                        continue;
                    };
                    let mut payload = vec![0u8; len];
                    if out.read_exact(&mut payload).await.is_err() {
                        break;
                    }
                    dispatch_frame(
                        kind,
                        stream_id,
                        seq,
                        payload,
                        &streams_reader,
                        &control_reader,
                    )
                    .await;
                }
                alive_reader.store(false, Ordering::SeqCst);
                fail_all_streams(&streams_reader);
            });
        } else {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let Ok(value) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    match value.get("type").and_then(|v| v.as_str()) {
                        Some("event") => {
                            if let Some(ev) = value.get("event") {
                                if let Some(parsed) = event_from_json(ev) {
                                    let sid = ev
                                        .get("stream_id")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(0) as u32;
                                    dispatch_event(parsed, sid, &streams_reader, &control_reader)
                                        .await;
                                }
                            }
                        }
                        Some("chunk") => {
                            let sid = value
                                .get("stream_id")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0) as u32;
                            let seq =
                                value.get("seq").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                            if let Some(b64) = value.get("pcm_b64").and_then(|v| v.as_str()) {
                                if let Some(raw) = decode_base64(b64) {
                                    let samples = decode_pcm_i16_le(&raw);
                                    let ev = PocketEvent::Audio {
                                        stream_id: sid,
                                        seq,
                                        samples,
                                    };
                                    dispatch_event(ev, sid, &streams_reader, &control_reader).await;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                alive_reader.store(false, Ordering::SeqCst);
                fail_all_streams(&streams_reader);
            });
        }

        // Wait for hello (model load + prewarm can take a few seconds).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
        let mut hello: Option<Value> = None;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, control_rx.recv()).await {
                Ok(Some(PocketEvent::Hello(v))) => {
                    hello = Some(v);
                    break;
                }
                Ok(Some(PocketEvent::Error { code, message, .. })) => {
                    let _ = child.start_kill();
                    return Err(VoiceError::provider(
                        "pocket_worker",
                        format!("Pocket-TTS-Startfehler: {code}: {message}"),
                    ));
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        let Some(hello) = hello else {
            let _ = child.start_kill();
            let tail: Vec<String> = stderr_tail.lock().unwrap().iter().cloned().collect();
            return Err(VoiceError::provider(
                "pocket_worker",
                format!(
                    "Pocket-TTS-Sidecar meldete kein 'hello' (stderr: {})",
                    tail.join(" | ")
                ),
            ));
        };
        *self.hello.lock().unwrap() = hello;
        *self.spawn_ms.lock().unwrap() = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(Arc::new(WorkerProcess {
            stdin_tx,
            child: Mutex::new(Some(child)),
            streams,
            control_rx: AsyncMutex::new(control_rx),
            alive,
            next_stream: AtomicU32::new(1),
        }))
    }
}

async fn dispatch_frame(
    kind: u8,
    stream_id: u32,
    seq: u32,
    payload: Vec<u8>,
    streams: &Arc<Mutex<HashMap<u32, mpsc::Sender<PocketEvent>>>>,
    control: &mpsc::UnboundedSender<PocketEvent>,
) {
    if kind == POCKET_KIND_PCM {
        let samples = decode_pcm_i16_le(&payload);
        let ev = PocketEvent::Audio {
            stream_id,
            seq,
            samples,
        };
        dispatch_event(ev, stream_id, streams, control).await;
    } else if kind == POCKET_KIND_EVENT {
        if let Ok(value) = serde_json::from_slice::<Value>(&payload) {
            if let Some(parsed) = event_from_json(&value) {
                let sid = value
                    .get("stream_id")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                dispatch_event(parsed, sid, streams, control).await;
            }
        }
    }
}

async fn dispatch_event(
    ev: PocketEvent,
    stream_id: u32,
    streams: &Arc<Mutex<HashMap<u32, mpsc::Sender<PocketEvent>>>>,
    control: &mpsc::UnboundedSender<PocketEvent>,
) {
    let terminal = matches!(ev, PocketEvent::Done { .. } | PocketEvent::Error { .. });
    if stream_id != 0 {
        let sender = streams.lock().unwrap().get(&stream_id).cloned();
        if let Some(tx) = sender {
            let _ = tx.send(ev).await;
            if terminal {
                streams.lock().unwrap().remove(&stream_id);
            }
            return;
        }
        if terminal {
            return;
        }
    }
    let _ = control.send(ev);
}

fn fail_all_streams(streams: &Arc<Mutex<HashMap<u32, mpsc::Sender<PocketEvent>>>>) {
    let pending: Vec<(u32, mpsc::Sender<PocketEvent>)> = streams.lock().unwrap().drain().collect();
    for (stream_id, tx) in pending {
        let _ = tx.try_send(PocketEvent::Error {
            stream_id,
            code: "worker_exited".to_string(),
            message: "Pocket-TTS-Worker wurde beendet".to_string(),
        });
    }
}

impl PocketWorker {
    fn record_error(&self, message: &str) {
        *self.last_error.lock().unwrap() = Some(message.to_string());
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }

    pub fn restarts(&self) -> u64 {
        self.restarts.load(Ordering::SeqCst)
    }

    pub fn startup_ms(&self) -> f64 {
        *self.spawn_ms.lock().unwrap()
    }

    pub fn hello(&self) -> Value {
        self.hello.lock().unwrap().clone()
    }

    pub async fn ensure_alive(&self) -> VoiceResult<()> {
        self.ensure_process().await.map(|_| ())
    }

    /// V05B-HF01: non-blocking liveness probe for health/status endpoints.
    /// Returns true if the inner lock is busy (an active synthesis implies a
    /// live worker) and false if the recorded process has exited.
    pub fn alive_cached(&self) -> bool {
        match self.inner.try_lock() {
            Ok(guard) => guard
                .as_ref()
                .map(|p| p.alive.load(Ordering::SeqCst))
                .unwrap_or(false),
            Err(_) => true,
        }
    }

    /// V05B: true when the persistent worker process is running (no respawn).
    pub async fn is_alive(&self) -> bool {
        let guard = self.inner.lock().await;
        guard
            .as_ref()
            .map(|p| p.alive.load(Ordering::SeqCst))
            .unwrap_or(false)
    }

    async fn ensure_process(&self) -> VoiceResult<Arc<WorkerProcess>> {
        let mut guard = self.inner.lock().await;
        if let Some(proc) = guard.as_ref() {
            if proc.alive.load(Ordering::SeqCst) {
                return Ok(proc.clone());
            }
        }
        let proc = self.spawn_process().await?;
        self.restarts.fetch_add(1, Ordering::SeqCst);
        *guard = Some(proc.clone());
        Ok(proc)
    }

    pub async fn synthesize_stream(
        &self,
        text: &str,
        voice: &str,
        speed: f32,
    ) -> VoiceResult<PocketStream> {
        let process = self.ensure_process().await?;
        let stream_id = process.next_stream.fetch_add(1, Ordering::SeqCst).max(1);
        let (tx, rx) = mpsc::channel::<PocketEvent>(6);
        process.streams.lock().unwrap().insert(stream_id, tx);
        let line = json!({
            "op": "synthesize",
            "stream_id": stream_id,
            "text": text,
            "voice": voice,
            "speed": speed,
        })
        .to_string();
        process.send_line(line);
        Ok(PocketStream {
            stream_id,
            rx,
            process,
            completed: false,
        })
    }

    pub async fn cancel_stream_async(&self, stream_id: u32) {
        let guard = self.inner.lock().await;
        if let Some(proc) = guard.as_ref() {
            proc.cancel_stream(stream_id);
        }
    }

    pub fn cancel_stream(&self, stream_id: u32) {
        if let Ok(guard) = self.inner.try_lock() {
            if let Some(proc) = guard.as_ref() {
                proc.cancel_stream(stream_id);
            }
        }
    }

    pub async fn set_voice(&self, voice: &str) -> VoiceResult<()> {
        let process = self.ensure_process().await?;
        process.send_line(json!({ "op": "set_voice", "voice": voice }).to_string());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let mut rx = process.control_rx.lock().await;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(VoiceError::retryable(
                    "pocket_timeout",
                    "Pocket-Stimmwechsel antwortete nicht",
                ));
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(PocketEvent::VoiceSet { .. })) => return Ok(()),
                Ok(Some(PocketEvent::Error { code, message, .. })) => {
                    return Err(VoiceError::provider(
                        "pocket_worker",
                        format!("{code}: {message}"),
                    ));
                }
                Ok(Some(_)) => continue,
                _ => {
                    return Err(VoiceError::retryable(
                        "pocket_worker_exited",
                        "Pocket-TTS-Worker beendete sich beim Stimmwechsel",
                    ));
                }
            }
        }
    }

    pub async fn unload(&self) {
        let mut guard = self.inner.lock().await;
        if let Some(proc) = guard.take() {
            proc.send_line(json!({ "op": "unload" }).to_string());
            tokio::time::sleep(Duration::from_millis(250)).await;
            proc.kill();
        }
    }

    pub async fn shutdown(&self) {
        let mut guard = self.inner.lock().await;
        if let Some(proc) = guard.take() {
            proc.send_line(json!({ "op": "shutdown", "id": 1 }).to_string());
            tokio::time::sleep(Duration::from_millis(200)).await;
            proc.kill();
        }
    }

    pub fn record_last_error(&self, message: String) {
        self.record_error(&message);
    }
}

impl Drop for PocketWorker {
    fn drop(&mut self) {
        if let Ok(guard) = self.inner.try_lock() {
            if let Some(proc) = guard.as_ref() {
                proc.kill();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip() {
        let frame = encode_pocket_frame(POCKET_KIND_PCM, 42, 7, &[1, 2, 3, 4]);
        assert_eq!(frame.len(), POCKET_HEADER_LEN + 4);
        let mut header = [0u8; POCKET_HEADER_LEN];
        header.copy_from_slice(&frame[..POCKET_HEADER_LEN]);
        let (kind, stream_id, seq, len) = decode_pocket_header(&header).unwrap();
        assert_eq!(kind, POCKET_KIND_PCM);
        assert_eq!(stream_id, 42);
        assert_eq!(seq, 7);
        assert_eq!(len, 4);
        assert_eq!(&frame[POCKET_HEADER_LEN..], &[1, 2, 3, 4]);
    }

    #[test]
    fn header_rejects_bad_magic() {
        let mut header = [0u8; POCKET_HEADER_LEN];
        header[..4].copy_from_slice(b"XXXX");
        assert!(decode_pocket_header(&header).is_none());
    }

    #[test]
    fn pcm_i16_decoding_scales_samples() {
        let bytes = [0x00, 0x00, 0xFF, 0x7F, 0x00, 0x80];
        let samples = decode_pcm_i16_le(&bytes);
        assert_eq!(samples.len(), 3);
        assert!((samples[0]).abs() < 1e-6);
        assert!((samples[1] - (32767.0 / 32768.0)).abs() < 1e-4);
        assert!((samples[2] + 1.0).abs() < 1e-6);
    }

    #[test]
    fn base64_decoding_matches_known_input() {
        assert_eq!(decode_base64("RlZCMQ==").unwrap(), b"FVB1".to_vec());
        assert_eq!(decode_base64("").unwrap(), Vec::<u8>::new());
        assert!(decode_base64("@@@").is_none());
    }

    #[test]
    fn json_events_parse_end_and_error() {
        let end = event_from_json(&json!({
            "stage": "end", "stream_id": 5, "chunks": 12, "total_samples": 24000,
            "duration_ms": 1000.0, "synth_ms": 230.0, "rtf": 0.23, "cancelled": false,
            "first_frame_ms": 88.0
        }))
        .unwrap();
        match end {
            PocketEvent::Done {
                stream_id,
                chunks,
                cancelled,
                first_frame_ms,
                ..
            } => {
                assert_eq!(stream_id, 5);
                assert_eq!(chunks, 12);
                assert!(!cancelled);
                assert_eq!(first_frame_ms, Some(88.0));
            }
            _ => panic!("wrong event"),
        }
        let err = event_from_json(&json!({
            "stage": "error", "stream_id": 5, "code": "synth_failed", "message": "boom"
        }))
        .unwrap();
        match err {
            PocketEvent::Error { code, message, .. } => {
                assert_eq!(code, "synth_failed");
                assert_eq!(message, "boom");
            }
            _ => panic!("wrong event"),
        }
    }

    #[test]
    fn json_events_parse_start_voice_and_control() {
        assert!(matches!(
            event_from_json(&json!({
                "stage": "start", "stream_id": 1, "sample_rate": 24000, "voice": "juergen"
            })),
            Some(PocketEvent::Start { sample_rate: 24000, .. })
        ));
        assert!(matches!(
            event_from_json(&json!({"stage": "voice_set", "voice": "anna", "load_ms": 120.0})),
            Some(PocketEvent::VoiceSet { .. })
        ));
        assert!(matches!(
            event_from_json(&json!({"stage": "cancel_ack", "stream_id": 3, "hit": true})),
            Some(PocketEvent::CancelAck { hit: true, .. })
        ));
        assert!(matches!(
            event_from_json(&json!({"stage": "hello", "ready": true, "sample_rate": 24000})),
            Some(PocketEvent::Hello(_))
        ));
    }

    #[test]
    fn unknown_event_is_ignored() {
        assert!(event_from_json(&json!({"stage": "something_new"})).is_none());
    }
}
