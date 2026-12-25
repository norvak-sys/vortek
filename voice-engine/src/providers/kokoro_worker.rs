//! Rust side of the Kokoro-ONNX CPU sidecar (`sidecars/kokoro_tts_worker.py`).
//!
//! The worker is persistent, CPU-only (2 ONNX/OMP threads) and never loads a
//! GPU model. It accepts per-segment IPA + text, validates IPA against the
//! model vocabulary, removes `(en)`/`(de)` markers and falls back to text.

use crate::error::{VoiceError, VoiceResult};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, Mutex as AsyncMutex};

#[derive(Debug, Clone)]
pub struct KokoroWorkerOptions {
    pub python: PathBuf,
    pub script: PathBuf,
    pub model_dir: PathBuf,
    pub threads: u32,
}

#[derive(Debug)]
struct PendingEntry {
    tx: oneshot::Sender<WorkerReply>,
}

#[derive(Debug)]
struct WorkerReply {
    ok: bool,
    data: Option<Value>,
    error_code: Option<String>,
    error_message: Option<String>,
}

pub struct KokoroWorker {
    stdin: AsyncMutex<tokio::process::ChildStdin>,
    pending: Arc<Mutex<HashMap<u64, PendingEntry>>>,
    next_id: AtomicU64,
    child: Mutex<Option<Child>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    hello: OnceLock<Value>,
    startup_ms: OnceLock<f64>,
    loaded: Arc<Mutex<bool>>,
}

impl KokoroWorker {
    pub async fn spawn(opts: KokoroWorkerOptions) -> VoiceResult<Arc<Self>> {
        if !opts.script.is_file() {
            return Err(VoiceError::config(format!(
                "Kokoro-TTS-Skript fehlt: {}",
                opts.script.display()
            )));
        }
        if !opts.python.is_file() {
            return Err(VoiceError::config(format!(
                "Kokoro-TTS-Python fehlt: {} (eigene venv ~/.ferrum/voice-venv-v05)",
                opts.python.display()
            )));
        }
        if !opts.model_dir.is_dir() {
            return Err(VoiceError::config(format!(
                "Kokoro-Modellordner fehlt: {} (kein Download, vorhandene Modelle pruefen)",
                opts.model_dir.display()
            )));
        }
        let threads = opts.threads.clamp(1, 4);
        let mut cmd = Command::new(&opts.python);
        cmd.arg(&opts.script)
            .arg("--model-dir")
            .arg(&opts.model_dir)
            .arg("--threads")
            .arg(threads.to_string())
            .env("CUDA_VISIBLE_DEVICES", "")
            .env("OMP_NUM_THREADS", threads.to_string())
            .env("OPENBLAS_NUM_THREADS", threads.to_string())
            .env("MKL_NUM_THREADS", threads.to_string())
            .env("NUMEXPR_NUM_THREADS", threads.to_string())
            .env("ONNX_PROVIDER", "CPUExecutionProvider")
            .env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONUTF8", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let t0 = Instant::now();
        let mut child = cmd.spawn().map_err(|e| {
            VoiceError::provider(
                "kokoro_worker",
                format!("Kokoro-TTS-Sidecar konnte nicht starten: {e}"),
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| VoiceError::provider("kokoro_worker", "Kokoro-TTS-stdin fehlt"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| VoiceError::provider("kokoro_worker", "Kokoro-TTS-stdout fehlt"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| VoiceError::provider("kokoro_worker", "Kokoro-TTS-stderr fehlt"))?;
        let pending: Arc<Mutex<HashMap<u64, PendingEntry>>> = Arc::new(Mutex::new(HashMap::new()));
        let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let pending_reader = pending.clone();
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
                let Some(id) = value.get("id").and_then(|v| v.as_u64()) else {
                    continue;
                };
                let reply = WorkerReply {
                    ok: value.get("ok").and_then(|v| v.as_bool()).unwrap_or(false),
                    data: value.get("data").cloned(),
                    error_code: value
                        .pointer("/error/code")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    error_message: value
                        .pointer("/error/message")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                };
                let waiter = pending_reader.lock().unwrap().remove(&id);
                if let Some(entry) = waiter {
                    let _ = entry.tx.send(reply);
                }
            }
            let mut map = pending_reader.lock().unwrap();
            for (_, entry) in map.drain() {
                let _ = entry.tx.send(WorkerReply {
                    ok: false,
                    data: None,
                    error_code: Some("kokoro_worker_exited".to_string()),
                    error_message: Some("Kokoro-TTS-Sidecar wurde beendet".to_string()),
                });
            }
        });
        let stderr_reader = stderr_tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut tail = stderr_reader.lock().unwrap();
                tail.push_back(line);
                while tail.len() > 60 {
                    tail.pop_front();
                }
            }
        });
        let worker = Arc::new(Self {
            stdin: AsyncMutex::new(stdin),
            pending,
            next_id: AtomicU64::new(1),
            child: Mutex::new(Some(child)),
            stderr_tail,
            hello: OnceLock::new(),
            startup_ms: OnceLock::new(),
            loaded: Arc::new(Mutex::new(false)),
        });
        let hello = worker
            .request_with_timeout("hello", json!({}), Duration::from_secs(25))
            .await
            .map_err(|e| {
                VoiceError::provider(
                    "kokoro_worker",
                    format!(
                        "Kokoro-TTS-Sidecar-Start fehlgeschlagen: {} | stderr: {}",
                        e.message,
                        worker.stderr_tail()
                    ),
                )
            })?;
        let _ = worker.hello.set(hello);
        let _ = worker.startup_ms.set(t0.elapsed().as_secs_f64() * 1000.0);
        Ok(worker)
    }

    async fn request_with_timeout(&self, op: &str, params: Value, timeout: Duration) -> VoiceResult<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, PendingEntry { tx });
        let mut object = params.as_object().cloned().unwrap_or_default();
        object.insert("id".to_string(), json!(id));
        object.insert("op".to_string(), json!(op));
        let line = serde_json::to_string(&Value::Object(object))
            .map_err(|e| VoiceError::provider("kokoro_worker", format!("Anfrage nicht serialisierbar: {e}")))?
            + "\n";
        {
            let mut stdin = self.stdin.lock().await;
            if let Err(e) = stdin.write_all(line.as_bytes()).await {
                self.pending.lock().unwrap().remove(&id);
                return Err(VoiceError::retryable(
                    "kokoro_worker_write_failed",
                    format!("Kokoro-TTS-stdin: {e}"),
                ));
            }
            if let Err(e) = stdin.flush().await {
                self.pending.lock().unwrap().remove(&id);
                return Err(VoiceError::retryable(
                    "kokoro_worker_write_failed",
                    format!("Kokoro-TTS-flush: {e}"),
                ));
            }
        }
        let reply = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => {
                self.pending.lock().unwrap().remove(&id);
                return Err(VoiceError::retryable(
                    "kokoro_worker_failed",
                    "Kokoro-TTS-Antwortkanal geschlossen",
                ));
            }
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                return Err(VoiceError::retryable(
                    "kokoro_worker_timeout",
                    format!("Kokoro-TTS-Operation '{op}' ueberschritt Zeitlimit"),
                ));
            }
        };
        if reply.ok {
            if op == "load" || op == "synthesize" {
                *self.loaded.lock().unwrap() = true;
            }
            Ok(reply.data.unwrap_or(Value::Null))
        } else {
            let code = reply.error_code.unwrap_or_else(|| format!("{op}_failed"));
            let message = reply
                .error_message
                .unwrap_or_else(|| "Kokoro-TTS meldete einen Fehler".to_string());
            Err(VoiceError::retryable(code, message))
        }
    }

    pub async fn request(&self, op: &str, params: Value) -> VoiceResult<Value> {
        let timeout = match op {
            "synthesize" => Duration::from_secs(180),
            "load" => Duration::from_secs(90),
            _ => Duration::from_secs(20),
        };
        self.request_with_timeout(op, params, timeout).await
    }

    pub async fn load(&self) -> VoiceResult<Value> {
        self.request("load", json!({})).await
    }

    pub fn hello(&self) -> &Value {
        self.hello.get().unwrap_or(&Value::Null)
    }

    pub fn startup_ms(&self) -> f64 {
        *self.startup_ms.get().unwrap_or(&0.0)
    }

    pub fn is_loaded(&self) -> bool {
        *self.loaded.lock().unwrap()
    }

    pub fn alive_cached(&self) -> bool {
        if let Ok(mut guard) = self.child.lock() {
            match guard.as_mut() {
                Some(child) => matches!(child.try_wait(), Ok(None)),
                None => false,
            }
        } else {
            true
        }
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr_tail
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(" | ")
    }

    pub async fn shutdown(&self) {
        let _ = self
            .request_with_timeout("shutdown", json!({}), Duration::from_secs(3))
            .await;
        let child = { self.child.lock().unwrap().take() };
        if let Some(mut child) = child {
            let _ = child.kill().await;
        }
        *self.loaded.lock().unwrap() = false;
    }
}

impl Drop for KokoroWorker {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(child) = guard.as_mut() {
                let _ = child.start_kill();
            }
        }
    }
}
