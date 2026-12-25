//! Rust side of the local openWakeWord sidecar (`sidecars/wake_worker.py`).
//!
//! The worker runs the openWakeWord ONNX pipeline (melspectrogram + embedding +
//! hey_jarvis_v0.1) with onnxruntime/numpy in a separate Python process. The
//! engine feeds microphone frames only while it waits for the wake word in
//! IDLE, so the worker costs nothing while listening, thinking or speaking.

use crate::error::{VoiceError, VoiceResult};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{broadcast, mpsc, oneshot};

#[derive(Debug, Clone)]
pub struct WakeWorkerOptions {
    pub python: String,
    pub script: PathBuf,
    pub models_dir: PathBuf,
    pub threshold: f32,
    pub warmup_frames: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct WakeScore {
    pub score: f32,
    pub infer_ms: f32,
    pub frame: u64,
}

#[derive(Debug, Clone)]
pub struct WakeWorkerInfo {
    pub model: String,
    pub models_dir: String,
    pub threshold: f32,
    pub ready_ms: f64,
}

enum WakeCmd {
    Audio(Vec<i16>),
    Reset,
    Shutdown,
}

pub struct WakeWorker {
    tx: mpsc::UnboundedSender<WakeCmd>,
    scores: broadcast::Sender<WakeScore>,
    child: Mutex<Option<Child>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    info: WakeWorkerInfo,
    opts: WakeWorkerOptions,
}

impl WakeWorker {
    pub async fn spawn(opts: WakeWorkerOptions) -> VoiceResult<Arc<Self>> {
        if !opts.script.is_file() {
            return Err(VoiceError::config(format!(
                "Wake-Worker-Skript fehlt: {}",
                opts.script.display()
            )));
        }
        for name in ["melspectrogram.onnx", "embedding_model.onnx", "hey_jarvis_v0.1.onnx"] {
            let path = opts.models_dir.join(name);
            if !path.is_file() {
                return Err(VoiceError::config(format!(
                    "Wake-Word-Modell fehlt: {} (fetch-models.py --manifest models/manifest-v03.json)",
                    path.display()
                )));
            }
        }
        let mut cmd = Command::new(&opts.python);
        cmd.arg(&opts.script)
            .arg("--models-dir")
            .arg(&opts.models_dir)
            .arg("--threshold")
            .arg(format!("{:.3}", opts.threshold))
            .arg("--warmup-frames")
            .arg(opts.warmup_frames.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let t0 = std::time::Instant::now();
        let mut child = cmd.spawn().map_err(|e| {
            VoiceError::provider(
                "wake_worker",
                format!("Wake-Worker '{}' konnte nicht starten: {e}", opts.python),
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| VoiceError::provider("wake_worker", "Wake-Worker-stdin fehlt"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| VoiceError::provider("wake_worker", "Wake-Worker-stdout fehlt"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| VoiceError::provider("wake_worker", "Wake-Worker-stderr fehlt"))?;

        let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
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

        let (ready_tx, ready_rx) = oneshot::channel::<Value>();
        let (scores_tx, _) = broadcast::channel::<WakeScore>(256);
        let scores_reader = scores_tx.clone();
        let mut ready_tx = Some(ready_tx);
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
                    Some("ready") => {
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(value);
                        }
                    }
                    Some("score") => {
                        let score = value.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                        let infer_ms = value.get("inferMs").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                        let frame = value.get("frame").and_then(|v| v.as_u64()).unwrap_or(0);
                        let _ = scores_reader.send(WakeScore { score, infer_ms, frame });
                    }
                    Some("error") => {
                        let msg = value.get("message").and_then(|v| v.as_str()).unwrap_or("unbekannt");
                        eprintln!("[ferrum-voice] Wake-Worker-Fehler: {msg}");
                    }
                    _ => {}
                }
            }
        });

        let (tx, mut rx) = mpsc::unbounded_channel::<WakeCmd>();
        tokio::spawn(async move {
            let mut stdin: ChildStdin = stdin;
            while let Some(cmd) = rx.recv().await {
                let write_result = match cmd {
                    WakeCmd::Audio(samples) => {
                        let mut payload = Vec::with_capacity(samples.len() * 2);
                        for s in samples {
                            payload.extend_from_slice(&s.to_le_bytes());
                        }
                        let mut buf = Vec::with_capacity(5 + payload.len());
                        buf.push(0u8);
                        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
                        buf.extend_from_slice(&payload);
                        stdin.write_all(&buf).await
                    }
                    WakeCmd::Reset => stdin.write_all(&[1u8, 0, 0, 0, 0]).await,
                    WakeCmd::Shutdown => {
                        let _ = stdin.write_all(&[2u8, 0, 0, 0, 0]).await;
                        let _ = stdin.flush().await;
                        break;
                    }
                };
                if write_result.is_err() {
                    break;
                }
            }
        });

        let ready = match tokio::time::timeout(Duration::from_secs(45), ready_rx).await {
            Ok(Ok(value)) => value,
            Ok(Err(_)) => {
                let _ = child.kill().await;
                return Err(VoiceError::provider(
                    "wake_worker",
                    "Wake-Worker wurde beendet, bevor er bereit war",
                ));
            }
            Err(_) => {
                let _ = child.kill().await;
                let tail = stderr_tail.lock().unwrap().iter().cloned().collect::<Vec<_>>().join(" | ");
                return Err(VoiceError::provider(
                    "wake_worker",
                    format!("Wake-Worker-Start ueberschritt Zeitlimit | stderr: {tail}"),
                ));
            }
        };
        let model = ready
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("hey_jarvis_v0.1")
            .to_string();
        let info = WakeWorkerInfo {
            model,
            models_dir: opts.models_dir.to_string_lossy().to_string(),
            threshold: opts.threshold,
            ready_ms: t0.elapsed().as_secs_f64() * 1000.0,
        };
        Ok(Arc::new(Self {
            tx,
            scores: scores_tx,
            child: Mutex::new(Some(child)),
            stderr_tail,
            info,
            opts,
        }))
    }

    pub fn info(&self) -> &WakeWorkerInfo {
        &self.info
    }

    /// V06B-HF01: spawn options for controlled auto-restart after an exit.
    pub fn options(&self) -> WakeWorkerOptions {
        self.opts.clone()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<WakeScore> {
        self.scores.subscribe()
    }

    /// Feed one microphone frame (16 kHz mono f32). Non-blocking.
    pub fn feed(&self, frame: &[f32]) {
        if frame.is_empty() {
            return;
        }
        let samples: Vec<i16> = frame
            .iter()
            .map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16)
            .collect();
        let _ = self.tx.send(WakeCmd::Audio(samples));
    }

    /// Reset the model buffers (called when leaving the wake gate).
    pub fn reset(&self) {
        let _ = self.tx.send(WakeCmd::Reset);
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr_tail.lock().unwrap().iter().cloned().collect::<Vec<_>>().join(" | ")
    }

    /// HF01: non-blocking liveness check for health/status endpoints.
    pub fn alive(&self) -> bool {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(child) = guard.as_mut() {
                matches!(child.try_wait(), Ok(None))
            } else {
                false
            }
        } else {
            true
        }
    }

    pub async fn shutdown(&self) {
        let _ = self.tx.send(WakeCmd::Shutdown);
        tokio::time::sleep(Duration::from_millis(40)).await;
        if let Some(mut child) = self.child.lock().unwrap().take() {
            let _ = child.kill().await;
        }
    }
}

impl Drop for WakeWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(WakeCmd::Shutdown);
        if let Ok(mut guard) = self.child.lock() {
            if let Some(child) = guard.as_mut() {
                let _ = child.start_kill();
            }
        }
    }
}

/// Diagnostic helper: run the worker's `--selftest` on a WAV file.
pub fn selftest_json(python: &str, script: &PathBuf, models_dir: &PathBuf, wav: Option<&PathBuf>) -> VoiceResult<Value> {
    let mut cmd = std::process::Command::new(python);
    cmd.arg(script)
        .arg("--models-dir")
        .arg(models_dir)
        .arg("--selftest");
    if let Some(w) = wav {
        cmd.arg("--wav").arg(w);
    }
    let out = cmd.output().map_err(|e| VoiceError::provider("wake_selftest", format!("Start fehlgeschlagen: {e}")))?;
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(text.trim()).map_err(|e| {
        VoiceError::provider(
            "wake_selftest",
            format!("ungueltige Ausgabe: {e} | stderr: {}", String::from_utf8_lossy(&out.stderr)),
        )
    })
}

#[allow(dead_code)]
pub fn wake_info_json(info: &WakeWorkerInfo) -> Value {
    json!({
        "model": info.model,
        "modelsDir": info.models_dir,
        "threshold": info.threshold,
        "readyMs": info.ready_ms,
    })
}
