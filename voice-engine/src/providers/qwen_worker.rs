//! Rust side of the optional Qwen3-TTS sidecar (`sidecars/qwen_tts_worker.py`).
//!
//! The sidecar runs in its own Python environment (Torch/CUDA) and is spawned
//! lazily only in the QUALITY performance profile. Its model is unloaded on
//! profile changes, idle timeout or shutdown to release VRAM.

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
pub struct QwenWorkerOptions {
    pub python: PathBuf,
    pub script: PathBuf,
    pub model_dir: PathBuf,
    pub vram_fraction: f32,
    pub idle_unload_ms: u64,
    pub allow_cpu: bool,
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

pub struct QwenWorker {
    stdin: AsyncMutex<tokio::process::ChildStdin>,
    pending: Arc<Mutex<HashMap<u64, PendingEntry>>>,
    next_id: AtomicU64,
    child: Mutex<Option<Child>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    hello: OnceLock<Value>,
    startup_ms: OnceLock<f64>,
}

impl QwenWorker {
    pub async fn spawn(opts: QwenWorkerOptions) -> VoiceResult<Arc<Self>> {
        if !opts.script.is_file() {
            return Err(VoiceError::config(format!(
                "Qwen-TTS-Skript fehlt: {}",
                opts.script.display()
            )));
        }
        if !opts.python.is_file() {
            return Err(VoiceError::config(format!(
                "Qwen-TTS-Python fehlt: {} (eigene venv ~/.ferrum/voice-venv-v04)",
                opts.python.display()
            )));
        }
        let mut cmd = Command::new(&opts.python);
        cmd.arg(&opts.script)
            .arg("--model-dir")
            .arg(&opts.model_dir)
            .arg("--vram-fraction")
            .arg(format!("{:.3}", opts.vram_fraction))
            .arg("--idle-unload-ms")
            .arg(opts.idle_unload_ms.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if opts.allow_cpu {
            cmd.arg("--allow-cpu");
        }
        let t0 = Instant::now();
        let mut child = cmd.spawn().map_err(|e| {
            VoiceError::provider("qwen_worker", format!("Qwen-TTS-Sidecar konnte nicht starten: {e}"))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| VoiceError::provider("qwen_worker", "Qwen-TTS-stdin fehlt"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| VoiceError::provider("qwen_worker", "Qwen-TTS-stdout fehlt"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| VoiceError::provider("qwen_worker", "Qwen-TTS-stderr fehlt"))?;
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
                    error_code: value.pointer("/error/code").and_then(|v| v.as_str()).map(|s| s.to_string()),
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
                    error_code: Some("worker_exited".to_string()),
                    error_message: Some("Qwen-TTS-Sidecar wurde beendet".to_string()),
                });
            }
        });
        let stderr_reader = stderr_tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut tail = stderr_reader.lock().unwrap();
                tail.push_back(line);
                while tail.len() > 40 {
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
        });
        let hello = worker
            .request_with_timeout("hello", json!({}), Duration::from_secs(30))
            .await
            .map_err(|e| {
                VoiceError::provider(
                    "qwen_worker",
                    format!(
                        "Qwen-TTS-Sidecar-Start fehlgeschlagen: {} | stderr: {}",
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
            .map_err(|e| VoiceError::provider("qwen_worker", format!("Anfrage nicht serialisierbar: {e}")))?
            + "\n";
        {
            let mut stdin = self.stdin.lock().await;
            if let Err(e) = stdin.write_all(line.as_bytes()).await {
                self.pending.lock().unwrap().remove(&id);
                return Err(VoiceError::retryable(
                    "qwen_worker_write_failed",
                    format!("Qwen-TTS-stdin: {e}"),
                ));
            }
            if let Err(e) = stdin.flush().await {
                self.pending.lock().unwrap().remove(&id);
                return Err(VoiceError::retryable(
                    "qwen_worker_write_failed",
                    format!("Qwen-TTS-flush: {e}"),
                ));
            }
        }
        let reply = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => {
                self.pending.lock().unwrap().remove(&id);
                return Err(VoiceError::retryable("qwen_worker_failed", "Qwen-TTS-Antwortkanal geschlossen"));
            }
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                return Err(VoiceError::retryable(
                    "qwen_worker_timeout",
                    format!("Qwen-TTS-Operation '{op}' ueberschritt Zeitlimit"),
                ));
            }
        };
        if reply.ok {
            Ok(reply.data.unwrap_or(Value::Null))
        } else {
            let code = reply.error_code.unwrap_or_else(|| format!("{op}_failed"));
            let message = reply.error_message.unwrap_or_else(|| "Qwen-TTS meldete einen Fehler".to_string());
            Err(VoiceError::retryable(code, message))
        }
    }

    pub async fn request(&self, op: &str, params: Value) -> VoiceResult<Value> {
        let timeout = match op {
            "synthesize" | "load" => Duration::from_secs(240),
            _ => Duration::from_secs(20),
        };
        self.request_with_timeout(op, params, timeout).await
    }

    pub fn hello(&self) -> &Value {
        self.hello.get().unwrap_or(&Value::Null)
    }

    pub fn startup_ms(&self) -> f64 {
        *self.startup_ms.get().unwrap_or(&0.0)
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr_tail.lock().unwrap().iter().cloned().collect::<Vec<_>>().join(" | ")
    }

    pub async fn unload(&self) {
        let _ = self.request_with_timeout("unload", json!({}), Duration::from_secs(15)).await;
    }

    pub async fn shutdown(&self) {
        let _ = self.request_with_timeout("shutdown", json!({}), Duration::from_secs(3)).await;
        let child = { self.child.lock().unwrap().take() };
        if let Some(mut child) = child {
            let _ = child.kill().await;
        }
    }
}

impl Drop for QwenWorker {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(child) = guard.as_mut() {
                let _ = child.start_kill();
            }
        }
    }
}
