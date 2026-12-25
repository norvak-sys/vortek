//! V06B: Rust client for the audio.cpp TTS sidecar (`sidecars/audio_cpp_worker.py`).
//!
//! The sidecar wraps the V06A-HF02 UnifiedAudioController and streams PCM16
//! chunks from audio.cpp (Qwen3-TTS Base native SSE streaming). Events are
//! forwarded as JSON lines; cancellation is cooperative via controller cancel.

use crate::error::{VoiceError, VoiceResult};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub struct AudioCppWorkerOptions {
    pub python: String,
    pub script: PathBuf,
    pub operating_profile: String,
    pub repo_root: PathBuf,
}

pub struct AudioCppWorker {
    stdin: tokio::sync::Mutex<tokio::process::ChildStdin>,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>,
    next_id: AtomicU64,
    child: Mutex<Option<Child>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    startup_ms: f64,
    alive: Arc<std::sync::atomic::AtomicBool>,
}

impl AudioCppWorker {
    pub async fn spawn(opts: AudioCppWorkerOptions) -> VoiceResult<Arc<Self>> {
        if !opts.script.is_file() {
            return Err(VoiceError::config(format!(
                "audio.cpp-TTS-Skript fehlt: {}",
                opts.script.display()
            )));
        }
        let t0 = Instant::now();
        let mut cmd = Command::new(&opts.python);
        cmd.arg(&opts.script)
            .arg("--operating-profile")
            .arg(&opts.operating_profile)
            .env("PYTHONPATH", opts.repo_root.to_string_lossy().to_string())
            .env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = cmd.spawn().map_err(|e| {
            VoiceError::provider("audiocpp_worker", format!("audio.cpp-Sidecar konnte nicht starten: {e}"))
        })?;
        let stdin = child.stdin.take().ok_or_else(|| VoiceError::provider("audiocpp_worker", "stdin fehlt"))?;
        let stdout = child.stdout.take().ok_or_else(|| VoiceError::provider("audiocpp_worker", "stdout fehlt"))?;
        let stderr = child.stderr.take().ok_or_else(|| VoiceError::provider("audiocpp_worker", "stderr fehlt"))?;
        let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>> = Arc::new(Mutex::new(HashMap::new()));
        let ready = Arc::new(tokio::sync::Notify::new());
        let ready_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let reader_pending = pending.clone();
        let reader_ready = ready.clone();
        let reader_ready_flag = ready_flag.clone();
        let reader_alive = alive.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        let line = line.trim();
                        if line.is_empty() {
                            continue;
                        }
                        let Ok(value) = serde_json::from_str::<Value>(line) else {
                            continue;
                        };
                        if value.get("type").and_then(|v| v.as_str()) == Some("ready") {
                            reader_ready_flag.store(true, Ordering::SeqCst);
                            reader_ready.notify_waiters();
                            continue;
                        }
                        if let Some(id) = value.get("id").and_then(|v| v.as_u64()) {
                            let typ = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
                            let terminal = matches!(typ, "done" | "error" | "cancelled");
                            let entry = {
                                let mut pending = reader_pending.lock().unwrap();
                                if terminal {
                                    pending.remove(&id)
                                } else {
                                    pending.get(&id).cloned()
                                }
                            };
                            if let Some(tx) = entry {
                                let _ = tx.send(value).await;
                            }
                        }
                    }
                    _ => break,
                }
            }
            reader_alive.store(false, Ordering::SeqCst);
            let mut pending = reader_pending.lock().unwrap();
            for (_, tx) in pending.drain() {
                let _ = tx.try_send(json!({"type":"error","code":"worker_exited","message":"audio.cpp-Sidecar wurde beendet"}));
            }
        });
        let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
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
        // Wait for the ready handshake (Python import + controller creation).
        let wait = async {
            while !ready_flag.load(Ordering::SeqCst) {
                ready.notified().await;
            }
        };
        if tokio::time::timeout(Duration::from_secs(25), wait).await.is_err() {
            let mut tail = stderr_tail.lock().unwrap().iter().cloned().collect::<Vec<_>>().join(" | ");
            if tail.is_empty() {
                tail = "keine stderr-Ausgabe".to_string();
            }
            return Err(VoiceError::provider(
                "audiocpp_worker",
                format!("audio.cpp-Sidecar meldet sich nicht rechtzeitig: {tail}"),
            ));
        }
        Ok(Arc::new(Self {
            stdin: tokio::sync::Mutex::new(stdin),
            pending,
            next_id: AtomicU64::new(1),
            child: Mutex::new(Some(child)),
            stderr_tail,
            startup_ms: t0.elapsed().as_secs_f64() * 1000.0,
            alive,
        }))
    }

    pub fn startup_ms(&self) -> f64 {
        self.startup_ms
    }

    pub fn alive_cached(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr_tail.lock().unwrap().iter().cloned().collect::<Vec<_>>().join(" | ")
    }

    async fn send_line(&self, value: &Value) -> VoiceResult<()> {
        let mut stdin = self.stdin.lock().await;
        let mut line = serde_json::to_vec(value).map_err(|e| VoiceError::provider("audiocpp_worker", e.to_string()))?;
        line.push(b'\n');
        stdin
            .write_all(&line)
            .await
            .map_err(|e| VoiceError::retryable("audiocpp_worker_exited", format!("audio.cpp-Sidecar-Schreibfehler: {e}")))?;
        stdin
            .flush()
            .await
            .map_err(|e| VoiceError::retryable("audiocpp_worker_exited", format!("audio.cpp-Sidecar-Flushfehler: {e}")))?;
        Ok(())
    }

    pub async fn start_synthesize(
        &self,
        text: &str,
        voice_profile_id: &str,
        speed: f32,
    ) -> VoiceResult<(u64, mpsc::Receiver<Value>)> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel(64);
        self.pending.lock().unwrap().insert(id, tx);
        let msg = json!({
            "op": "synthesize",
            "id": id,
            "text": text,
            "voice_profile_id": voice_profile_id,
            "speed": speed,
        });
        if let Err(err) = self.send_line(&msg).await {
            self.pending.lock().unwrap().remove(&id);
            return Err(err);
        }
        Ok((id, rx))
    }

    pub async fn cancel(&self, id: u64) {
        let _ = self.send_line(&json!({"op": "cancel", "id": id})).await;
    }

    pub async fn finish(&self, id: u64) {
        self.pending.lock().unwrap().remove(&id);
    }

    pub async fn unload(&self) {
        let _ = self.send_line(&json!({"op": "unload", "id": 0})).await;
    }

    /// V06B-HF01: forward the operating mode so the audio runtime applies the
    /// new LRU / idle-unload policy and releases disallowed GPU models.
    pub async fn set_operating_profile(&self, profile: &str) {
        let _ = self
            .send_line(&json!({"op": "set_profile", "id": 0, "profile": profile}))
            .await;
    }

    pub async fn shutdown(&self) {
        let _ = self.send_line(&json!({"op": "shutdown"})).await;
        let child = { self.child.lock().unwrap().take() };
        if let Some(mut child) = child {
            // V06B: let the sidecar run controller.shutdown() so audiocpp_server.exe
            // and its GPU models are stopped cleanly. Killing Python immediately
            // left an orphaned audiocpp_server.exe holding VRAM after GAMING/ECO.
            match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
                Ok(_) => {}
                Err(_) => {
                    let _ = child.kill().await;
                }
            }
        }
    }
}

/// Decode a hex string of little-endian PCM16 samples to normalized f32.
pub fn decode_pcm16_hex(hex: &str) -> VoiceResult<Vec<f32>> {
    let bytes = hex.as_bytes();
    if bytes.len() % 4 != 0 {
        return Err(VoiceError::provider("audiocpp_worker", "ungueltige PCM16-Hex-Laenge"));
    }
    let mut out = Vec::with_capacity(bytes.len() / 4);
    let nib = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    for chunk in bytes.chunks_exact(4) {
        let (Some(h0), Some(l0), Some(h1), Some(l1)) = (nib(chunk[0]), nib(chunk[1]), nib(chunk[2]), nib(chunk[3])) else {
            return Err(VoiceError::provider("audiocpp_worker", "ungueltiges Hex-Zeichen in PCM16"));
        };
        let lo = ((h0 << 4) | l0) as u16;
        let hi = ((h1 << 4) | l1) as u16;
        let sample = ((hi << 8) | lo) as i16;
        out.push(sample as f32 / 32768.0);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_pcm16_hex() {
        assert_eq!(decode_pcm16_hex("00000080ffff").unwrap().len(), 3);
        assert_eq!(decode_pcm16_hex("0000").unwrap()[0], 0.0);
        assert_eq!(decode_pcm16_hex("ffff").unwrap()[0], -1.0 / 32768.0);
        assert!(decode_pcm16_hex("zzzz").is_err());
    }
}
