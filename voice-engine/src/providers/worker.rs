use crate::audio::{read_wav_mono_f32, write_wav_i16, TARGET_SAMPLE_RATE};
use crate::diag;
use crate::error::{VoiceError, VoiceResult};
use crate::providers::{ProviderInfo, SttProvider, SttResult, TtsAudio, TtsProvider};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{broadcast, oneshot, Mutex as AsyncMutex, Notify};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Maximum automatic restarts of the STT/Piper sidecar inside one window
/// before a bounded cooldown is applied.
const MAX_RESTARTS_PER_WINDOW: usize = 5;
const RESTART_WINDOW: Duration = Duration::from_secs(60);
const RESTART_COOLDOWN: Duration = Duration::from_secs(15);

pub fn temp_file(prefix: &str, extension: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("ferrum-voice");
    let _ = std::fs::create_dir_all(&dir);
    let n = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    dir.join(format!("{prefix}-{}-{n}.{extension}", std::process::id()))
}

#[derive(Debug, Clone)]
pub struct LocalWorkerOptions {
    pub python: String,
    pub script: PathBuf,
    pub stt_dir: Option<PathBuf>,
    pub tts_dir: Option<PathBuf>,
    pub vad_model: Option<PathBuf>,
    pub voiceid_model: Option<PathBuf>,
    pub voice_profile: Option<PathBuf>,
    /// V04: directory with Canora German ONNX model + voices + g2p_de.py.
    pub canora_dir: Option<PathBuf>,
    pub threads: u32,
    pub preload: bool,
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

#[derive(Debug, Clone)]
struct ExitInfo {
    code: Option<i32>,
    at_ms: u64,
    reason: String,
}

enum CallFailure {
    /// IPC/process failure: the connection is dead or hung and must be replaced.
    Ipc(String, String),
    /// The sidecar answered with ok=false; the process itself is healthy.
    Remote(VoiceError),
}

struct Conn {
    id: u64,
    stdin: AsyncMutex<ChildStdin>,
    pending: Arc<Mutex<HashMap<u64, PendingEntry>>>,
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
}

impl Conn {
    fn kill(&self) {
        if let Some(tx) = self.kill_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }
}

#[derive(Debug, Default)]
struct RecoveryState {
    restarts: u64,
    attempts: Vec<Instant>,
    consecutive_failures: u32,
    last_error: Option<String>,
    last_restart_ms: Option<u64>,
    failed_until: Option<Instant>,
    recovering: bool,
}

/// Persistent JSON-lines sidecar for local sherpa-onnx STT and Piper TTS.
///
/// V05B-HF01: the reader tolerates non-UTF-8 bytes (lossy decoding), never
/// stops on a single malformed line, detects process exits with the real exit
/// code, and transparently restarts a dead/hung sidecar with bounded retries.
pub struct LocalWorker {
    opts: LocalWorkerOptions,
    conn: AsyncMutex<Option<Arc<Conn>>>,
    next_id: AtomicU64,
    next_conn_id: AtomicU64,
    recovery: Mutex<RecoveryState>,
    last_exit: Arc<Mutex<Option<ExitInfo>>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    hello: Mutex<Value>,
    startup_ms: Mutex<f64>,
    shutting_down: AtomicBool,
    current_alive: Arc<AtomicBool>,
    current_conn_id: Arc<AtomicU64>,
    current_pid: Arc<AtomicU64>,
    events: broadcast::Sender<Value>,
    exit_notify: Arc<Notify>,
}

impl LocalWorker {
    /// A worker without a sidecar process, for tests that never reach it.
    #[cfg(test)]
    pub(crate) fn detached(opts: LocalWorkerOptions) -> Arc<Self> {
        Arc::new(Self {
            opts,
            conn: AsyncMutex::new(None),
            next_id: AtomicU64::new(1),
            next_conn_id: AtomicU64::new(1),
            recovery: Mutex::new(RecoveryState::default()),
            last_exit: Arc::new(Mutex::new(None)),
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
            hello: Mutex::new(Value::Null),
            startup_ms: Mutex::new(0.0),
            shutting_down: AtomicBool::new(false),
            current_alive: Arc::new(AtomicBool::new(false)),
            current_conn_id: Arc::new(AtomicU64::new(0)),
            current_pid: Arc::new(AtomicU64::new(0)),
            events: broadcast::channel(1).0,
            exit_notify: Arc::new(Notify::new()),
        })
    }

    pub async fn spawn(opts: LocalWorkerOptions) -> VoiceResult<Arc<Self>> {
        if !opts.script.is_file() {
            return Err(VoiceError::config(format!(
                "Sidecar-Skript fehlt: {}",
                opts.script.display()
            )));
        }
        let (events, _) = broadcast::channel(64);
        let worker = Arc::new(Self {
            opts,
            conn: AsyncMutex::new(None),
            next_id: AtomicU64::new(1),
            next_conn_id: AtomicU64::new(1),
            recovery: Mutex::new(RecoveryState::default()),
            last_exit: Arc::new(Mutex::new(None)),
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
            hello: Mutex::new(Value::Null),
            startup_ms: Mutex::new(0.0),
            shutting_down: AtomicBool::new(false),
            current_alive: Arc::new(AtomicBool::new(false)),
            current_conn_id: Arc::new(AtomicU64::new(0)),
            current_pid: Arc::new(AtomicU64::new(0)),
            events,
            exit_notify: Arc::new(Notify::new()),
        });
        let t0 = Instant::now();
        let conn = worker.spawn_conn(false).await.map_err(|e| {
            VoiceError::provider(
                "worker",
                format!(
                    "Sidecar-Start fehlgeschlagen: {} | stderr: {}",
                    e.message,
                    worker.stderr_tail()
                ),
            )
        })?;
        *worker.startup_ms.lock().unwrap() = t0.elapsed().as_secs_f64() * 1000.0;
        {
            let mut guard = worker.conn.lock().await;
            *guard = Some(conn);
        }
        diag::info(
            "worker",
            &format!(
                "STT/Piper-Sidecar bereit in {:.0} ms (pid {}, restarts 0)",
                *worker.startup_ms.lock().unwrap(),
                worker.pid().unwrap_or(0)
            ),
        );
        // Supervisor: restarts a dead sidecar automatically with bounded retries.
        let weak = Arc::downgrade(&worker);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let Some(w) = weak.upgrade() else {
                    break;
                };
                if w.shutting_down.load(Ordering::SeqCst) {
                    break;
                }
                if !w.current_alive.load(Ordering::SeqCst) {
                    if let Err(err) = w.ensure_conn().await {
                        // The recovery gate bounds attempts and applies cooldowns;
                        // avoid log spam while waiting for the cooldown.
                        if err.code != "worker_unavailable" && err.code != "worker_shutdown" {
                            diag::warn("worker", &format!("Sidecar-Neustart fehlgeschlagen: {} {}", err.code, err.message));
                        }
                    }
                }
            }
        });
        Ok(worker)
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    fn emit_worker(&self, payload: Value) {
        let _ = self.events.send(payload);
    }

    fn recovery_gate(&self) -> VoiceResult<()> {
        let now = Instant::now();
        let mut r = self.recovery.lock().unwrap();
        r.attempts.retain(|t| now.duration_since(*t) < RESTART_WINDOW);
        if let Some(until) = r.failed_until {
            if now < until {
                let secs = until.duration_since(now).as_secs().max(1);
                return Err(VoiceError::retryable(
                    "worker_unavailable",
                    format!("Sidecar-Neustartlimit erreicht, naechster Versuch in {secs}s"),
                ));
            }
            r.failed_until = None;
            r.attempts.clear();
        }
        if r.attempts.len() >= MAX_RESTARTS_PER_WINDOW {
            r.failed_until = Some(now + RESTART_COOLDOWN);
            r.recovering = false;
            let msg = format!(
                "Sidecar-Neustartlimit erreicht ({MAX_RESTARTS_PER_WINDOW} in {}s); Pause {}s",
                RESTART_WINDOW.as_secs(),
                RESTART_COOLDOWN.as_secs()
            );
            r.last_error = Some(msg.clone());
            drop(r);
            diag::error("worker", &msg);
            self.emit_worker(json!({
                "component": "stt-tts-sidecar",
                "status": "failed",
                "detail": msg,
                "restarts": self.restarts(),
            }));
            return Err(VoiceError::retryable("worker_unavailable", msg));
        }
        r.attempts.push(now);
        r.recovering = true;
        Ok(())
    }

    pub fn restarts(&self) -> u64 {
        self.recovery.lock().unwrap().restarts
    }

    pub fn is_alive(&self) -> bool {
        self.current_alive.load(Ordering::SeqCst)
    }

    pub fn pid(&self) -> Option<u32> {
        let pid = self.current_pid.load(Ordering::SeqCst);
        if pid == 0 { None } else { Some(pid as u32) }
    }

    /// Non-blocking health snapshot used by `/health` and `/v1/voice/status`.
    pub fn health_value(&self) -> Value {
        let alive = self.current_alive.load(Ordering::SeqCst);
        let r = self.recovery.lock().unwrap();
        let exit = self.last_exit.lock().unwrap().clone();
        let recovering = !alive && (r.recovering || r.failed_until.is_some());
        let status = if alive {
            "ok"
        } else if r.failed_until.is_some() {
            "failed"
        } else if recovering {
            "restarting"
        } else {
            "exited"
        };
        let failed_until_in_ms = r
            .failed_until
            .map(|u| u.saturating_duration_since(Instant::now()).as_millis() as u64);
        json!({
            "ok": alive,
            "alive": alive,
            "status": status,
            "recovering": recovering,
            "restarts": r.restarts,
            "consecutiveFailures": r.consecutive_failures,
            "lastError": r.last_error,
            "lastExitCode": exit.as_ref().and_then(|e| e.code),
            "lastExitReason": exit.as_ref().map(|e| e.reason.clone()),
            "lastExitAtMs": exit.as_ref().map(|e| e.at_ms),
            "lastRestartAtMs": r.last_restart_ms,
            "failedUntilMs": failed_until_in_ms,
        })
    }

    async fn spawn_conn(&self, is_restart: bool) -> VoiceResult<Arc<Conn>> {
        let opts = &self.opts;
        let mut cmd = Command::new(&opts.python);
        cmd.arg(&opts.script)
            .arg("--threads")
            .arg(opts.threads.to_string())
            .env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = &opts.stt_dir {
            cmd.arg("--stt-dir").arg(dir);
        }
        if let Some(dir) = &opts.tts_dir {
            cmd.arg("--tts-dir").arg(dir);
        }
        if let Some(vad) = &opts.vad_model {
            cmd.arg("--vad-model").arg(vad);
        }
        if let Some(model) = &opts.voiceid_model {
            cmd.arg("--voiceid-model").arg(model);
        }
        if let Some(profile) = &opts.voice_profile {
            cmd.arg("--voice-profile").arg(profile);
        }
        if let Some(dir) = &opts.canora_dir {
            cmd.arg("--canora-dir").arg(dir);
        }
        if opts.preload {
            cmd.arg("--preload");
        }
        let t0 = Instant::now();
        let mut child = cmd.spawn().map_err(|e| {
            VoiceError::provider(
                "worker",
                format!("Sidecar '{}' konnte nicht starten: {e}", opts.python),
            )
        })?;
        let pid = child.id().unwrap_or(0);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| VoiceError::provider("worker", "Sidecar-stdin fehlt"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| VoiceError::provider("worker", "Sidecar-stdout fehlt"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| VoiceError::provider("worker", "Sidecar-stderr fehlt"))?;
        let pending: Arc<Mutex<HashMap<u64, PendingEntry>>> = Arc::new(Mutex::new(HashMap::new()));
        let conn_id = self.next_conn_id.fetch_add(1, Ordering::SeqCst);
        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
        let current_alive = self.current_alive.clone();
        let current_conn_id = self.current_conn_id.clone();
        let current_pid = self.current_pid.clone();
        let last_exit = self.last_exit.clone();
        let exit_notify = self.exit_notify.clone();
        let events = self.events.clone();
        let pending_reader = pending.clone();
        let script_name = opts
            .script
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "sidecar".to_string());

        // Reader owns the child so dropping/killing the task always reaps the process.
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf: Vec<u8> = Vec::new();
            let mut exit_reason = "stdout_eof".to_string();
            loop {
                buf.clear();
                tokio::select! {
                    res = reader.read_until(b'\n', &mut buf) => {
                        match res {
                            Ok(0) => break,
                            Ok(_) => {
                                // HF01: tolerate malformed/non-UTF-8 bytes instead of
                                // terminating the reader (previous root cause).
                                let text = String::from_utf8_lossy(&buf);
                                let line = text.trim();
                                if line.is_empty() {
                                    continue;
                                }
                                match serde_json::from_str::<Value>(line) {
                                    Ok(value) => {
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
                                    Err(err) => {
                                        diag::warn(
                                            "worker",
                                            &format!("Sidecar-Ausgabe nicht als JSON lesbar: {err} ({} Bytes)", buf.len()),
                                        );
                                    }
                                }
                            }
                            Err(err) => {
                                exit_reason = format!("stdout_error: {err}");
                                break;
                            }
                        }
                    }
                    _ = &mut kill_rx => {
                        exit_reason = "killed".to_string();
                        let _ = child.start_kill();
                        break;
                    }
                }
            }
            // Only the current connection may mark the worker dead; a late exit
            // of an old connection must not mark a freshly restarted sidecar dead.
            if current_conn_id.load(Ordering::SeqCst) == conn_id {
                current_alive.store(false, Ordering::SeqCst);
                current_pid.store(0, Ordering::SeqCst);
            }
            let status = child.wait().await;
            let code = status.as_ref().ok().and_then(|s| s.code());
            let info = ExitInfo {
                code,
                at_ms: diag::now_ms(),
                reason: exit_reason.clone(),
            };
            *last_exit.lock().unwrap() = Some(info.clone());
            // Fail all pending calls cleanly.
            let mut map = pending_reader.lock().unwrap();
            for (_, entry) in map.drain() {
                let _ = entry.tx.send(WorkerReply {
                    ok: false,
                    data: None,
                    error_code: Some("worker_exited".to_string()),
                    error_message: Some(format!(
                        "Sidecar-Prozess wurde beendet ({} / Exit {:?})",
                        exit_reason, code
                    )),
                });
            }
            drop(map);
            diag::warn(
                "worker",
                &format!(
                    "{script_name} (pid {pid}) beendet: {exit_reason}, exit={:?}",
                    code
                ),
            );
            let _ = events.send(json!({
                "component": "stt-tts-sidecar",
                "status": "exited",
                "pid": pid,
                "exitCode": code,
                "detail": format!("Sidecar beendet ({exit_reason}, exit={:?})", code),
            }));
            exit_notify.notify_waiters();
        });

        let stderr_tail_reader = self.stderr_tail.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut buf: Vec<u8> = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf).trim().to_string();
                        if line.is_empty() {
                            continue;
                        }
                        {
                            let mut tail = stderr_tail_reader.lock().unwrap();
                            tail.push_back(line.clone());
                            while tail.len() > 80 {
                                tail.pop_front();
                            }
                        }
                        let short: String = line.chars().take(300).collect();
                        diag::info(&format!("stt-sidecar:{pid}"), &short);
                    }
                }
            }
        });

        let conn = Arc::new(Conn {
            id: conn_id,
            stdin: AsyncMutex::new(stdin),
            pending,
            kill_tx: Mutex::new(Some(kill_tx)),
        });
        self.current_conn_id.store(conn_id, Ordering::SeqCst);
        self.current_pid.store(pid as u64, Ordering::SeqCst);
        // HF01: stay unhealthy until the handshake has completed; a starting or
        // restarting sidecar is not ready for transcribe/synthesize yet.
        self.current_alive.store(false, Ordering::SeqCst);

        // Handshake
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        match Self::call_on_conn(&conn, id, "hello", &json!({}), Duration::from_secs(180)).await {
            Ok(hello) => {
                self.current_alive.store(true, Ordering::SeqCst);
                *self.hello.lock().unwrap() = hello.clone();
                if is_restart {
                    let mut r = self.recovery.lock().unwrap();
                    r.restarts += 1;
                    r.consecutive_failures = 0;
                    r.recovering = false;
                    r.last_error = None;
                    r.last_restart_ms = Some(diag::now_ms());
                    r.failed_until = None;
                    let restarts = r.restarts;
                    drop(r);
                    diag::info(
                        "worker",
                        &format!(
                            "STT/Piper-Sidecar neu gestartet (restart #{restarts}, pid {pid}, {:.0} ms)",
                            t0.elapsed().as_secs_f64() * 1000.0
                        ),
                    );
                    let _ = self.events.send(json!({
                        "kind": "voice.recovery",
                        "component": "stt-tts-sidecar",
                        "recovered": true,
                        "status": "restarted",
                        "pid": pid,
                        "restarts": restarts,
                        "detail": "Sidecar nach Absturz neu gestartet",
                    }));
                    let _ = self.events.send(json!({
                        "component": "stt-tts-sidecar",
                        "status": "restarted",
                        "pid": pid,
                        "restarts": restarts,
                        "detail": "Sidecar neu gestartet",
                    }));
                }
                Ok(conn)
            }
            Err(failure) => {
                conn.kill();
                let reason = match failure {
                    CallFailure::Ipc(code, msg) => format!("{code}: {msg}"),
                    CallFailure::Remote(err) => err.message,
                };
                {
                    let mut r = self.recovery.lock().unwrap();
                    r.last_error = Some(reason.clone());
                    if !is_restart {
                        r.recovering = false;
                    }
                }
                diag::error(
                    "worker",
                    &format!(
                        "Sidecar-Start/Handshake fehlgeschlagen (pid {pid}): {reason}"
                    ),
                );
                Err(VoiceError::provider(
                    "worker",
                    format!("Sidecar-Start fehlgeschlagen: {reason}"),
                ))
            }
        }
    }

    async fn ensure_conn(&self) -> VoiceResult<Arc<Conn>> {
        let mut guard = self.conn.lock().await;
        if let Some(conn) = guard.as_ref() {
            if self.current_alive.load(Ordering::SeqCst) {
                return Ok(conn.clone());
            }
            *guard = None;
        }
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(VoiceError::retryable("worker_shutdown", "Sidecar wird beendet"));
        }
        self.recovery_gate()?;
        self.emit_worker(json!({
            "component": "stt-tts-sidecar",
            "status": "restarting",
            "restarts": self.restarts(),
            "detail": "Sidecar wird neu gestartet",
        }));
        match self.spawn_conn(true).await {
            Ok(conn) => {
                *guard = Some(conn.clone());
                Ok(conn)
            }
            Err(err) => {
                {
                    let mut r = self.recovery.lock().unwrap();
                    r.consecutive_failures += 1;
                    r.last_error = Some(err.message.clone());
                }
                self.current_alive.store(false, Ordering::SeqCst);
                self.emit_worker(json!({
                    "component": "stt-tts-sidecar",
                    "status": "failed",
                    "restarts": self.restarts(),
                    "detail": err.message.clone(),
                }));
                Err(err)
            }
        }
    }

    async fn call_on_conn(
        conn: &Conn,
        id: u64,
        op: &str,
        params: &Value,
        timeout: Duration,
    ) -> Result<Value, CallFailure> {
        let (tx, rx) = oneshot::channel();
        conn.pending.lock().unwrap().insert(id, PendingEntry { tx });
        let mut object = params.as_object().cloned().unwrap_or_default();
        object.insert("id".to_string(), json!(id));
        object.insert("op".to_string(), json!(op));
        let line = match serde_json::to_string(&Value::Object(object)) {
            Ok(text) => text + "\n",
            Err(e) => {
                conn.pending.lock().unwrap().remove(&id);
                return Err(CallFailure::Remote(VoiceError::provider(
                    "worker",
                    format!("Anfrage nicht serialisierbar: {e}"),
                )));
            }
        };
        {
            let mut stdin = conn.stdin.lock().await;
            if let Err(e) = stdin.write_all(line.as_bytes()).await {
                conn.pending.lock().unwrap().remove(&id);
                return Err(CallFailure::Ipc(
                    "worker_write_failed".to_string(),
                    format!("Sidecar-stdin: {e}"),
                ));
            }
            if let Err(e) = stdin.flush().await {
                conn.pending.lock().unwrap().remove(&id);
                return Err(CallFailure::Ipc(
                    "worker_write_failed".to_string(),
                    format!("Sidecar-flush: {e}"),
                ));
            }
        }
        let reply = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => {
                conn.pending.lock().unwrap().remove(&id);
                return Err(CallFailure::Ipc(
                    "worker_failed".to_string(),
                    "Sidecar-Antwortkanal geschlossen".to_string(),
                ));
            }
            Err(_) => {
                conn.pending.lock().unwrap().remove(&id);
                return Err(CallFailure::Ipc(
                    "worker_timeout".to_string(),
                    format!("Sidecar-Operation '{op}' ueberschritt Zeitlimit ({}s)", timeout.as_secs()),
                ));
            }
        };
        if reply.ok {
            Ok(reply.data.unwrap_or(Value::Null))
        } else {
            let code = reply.error_code.unwrap_or_else(|| format!("{op}_failed"));
            let message = reply
                .error_message
                .unwrap_or_else(|| "Sidecar meldete einen Fehler".to_string());
            if matches!(code.as_str(), "worker_exited" | "worker_timeout" | "worker_failed") {
                Err(CallFailure::Ipc(code, message))
            } else {
                Err(CallFailure::Remote(VoiceError::retryable(code, message)))
            }
        }
    }

    pub async fn request(&self, op: &str, params: Value) -> VoiceResult<Value> {
        let timeout = if op == "transcribe" || op == "synthesize" {
            Duration::from_secs(120)
        } else {
            Duration::from_secs(30)
        };
        self.request_with_timeout(op, params, timeout).await
    }

    pub async fn request_with_timeout(
        &self,
        op: &str,
        params: Value,
        timeout: Duration,
    ) -> VoiceResult<Value> {
        let max_retries = if op == "shutdown" { 0 } else { 1 };
        let mut attempt = 0u8;
        loop {
            let conn = self.ensure_conn().await?;
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            match Self::call_on_conn(&conn, id, op, &params, timeout).await {
                Ok(value) => {
                    if self.current_alive.load(Ordering::SeqCst) {
                        let mut r = self.recovery.lock().unwrap();
                        if r.consecutive_failures > 0 || r.last_error.is_some() {
                            r.consecutive_failures = 0;
                            r.last_error = None;
                        }
                    }
                    return Ok(value);
                }
                Err(CallFailure::Remote(err)) => return Err(err),
                Err(CallFailure::Ipc(code, message)) => {
                    diag::warn(
                        "worker",
                        &format!("Sidecar-IPC-Fehler bei '{op}': {code}: {message}"),
                    );
                    {
                        let mut r = self.recovery.lock().unwrap();
                        r.consecutive_failures += 1;
                        r.last_error = Some(format!("{code}: {message}"));
                        r.recovering = true;
                    }
                    // Invalidate only this connection; a late failure of an old
                    // connection must never mark a freshly restarted worker dead.
                    {
                        let mut guard = self.conn.lock().await;
                        let is_current = guard
                            .as_ref()
                            .map(|current| current.id == conn.id)
                            .unwrap_or(false);
                        if is_current {
                            *guard = None;
                            self.current_alive.store(false, Ordering::SeqCst);
                        }
                    }
                    conn.kill();
                    if attempt < max_retries {
                        attempt += 1;
                        diag::warn(
                            "worker",
                            &format!("Wiederhole Sidecar-Operation '{op}' nach Neustart"),
                        );
                        continue;
                    }
                    return Err(VoiceError::retryable(code, message));
                }
            }
        }
    }

    pub fn hello(&self) -> Value {
        self.hello.lock().unwrap().clone()
    }

    pub fn startup_ms(&self) -> f64 {
        *self.startup_ms.lock().unwrap()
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
        self.shutting_down.store(true, Ordering::SeqCst);
        let conn = {
            let mut guard = self.conn.lock().await;
            guard.take()
        };
        if let Some(conn) = conn {
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            let _ = Self::call_on_conn(
                &conn,
                id,
                "shutdown",
                &json!({}),
                Duration::from_secs(2),
            )
            .await;
            conn.kill();
        }
        self.current_alive.store(false, Ordering::SeqCst);
    }
}

impl Drop for LocalWorker {
    fn drop(&mut self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.conn.try_lock() {
            if let Some(conn) = guard.take() {
                conn.kill();
            }
        }
    }
}

pub struct WorkerStt {
    worker: Arc<LocalWorker>,
    info: ProviderInfo,
}

impl WorkerStt {
    pub fn new(worker: Arc<LocalWorker>) -> Self {
        let hello = worker.hello();
        let model = hello
            .pointer("/stt/model")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let provider = hello
            .pointer("/stt/provider")
            .and_then(|v| v.as_str())
            .unwrap_or("sherpa-onnx")
            .to_string();
        Self {
            worker,
            info: ProviderInfo {
                id: "sherpa-onnx-stt".to_string(),
                provider,
                model,
                mock: false,
                note: Some("Lokaler sherpa-onnx Offline-Transducer (NeMo FastConformer German, int8)".to_string()),
            },
        }
    }
}

#[async_trait]
impl SttProvider for WorkerStt {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    fn health(&self) -> Value {
        json!({
            "ok": self.worker.health_value()["ok"],
            "worker": self.worker.health_value(),
        })
    }

    async fn transcribe(&self, audio: &[f32], sample_rate: u32, language: &str) -> VoiceResult<SttResult> {
        let t0 = Instant::now();
        let resampled;
        let pcm_16k: &[f32] = if sample_rate == TARGET_SAMPLE_RATE {
            audio
        } else {
            resampled = crate::audio::resample_linear(audio, sample_rate, TARGET_SAMPLE_RATE);
            &resampled
        };
        let wav_path = temp_file("stt", "wav");
        write_wav_i16(&wav_path, pcm_16k, TARGET_SAMPLE_RATE)?;
        let data = self
            .worker
            .request(
                "transcribe",
                json!({ "wav": wav_path.to_string_lossy(), "language": language }),
            )
            .await;
        let _ = std::fs::remove_file(&wav_path);
        let data = data?;
        let text = data.get("text").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let audio_ms = pcm_16k.len() as f64 * 1000.0 / TARGET_SAMPLE_RATE as f64;
        Ok(SttResult {
            text,
            provider: self.info.clone(),
            latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
            audio_ms,
        })
    }
}

pub struct WorkerTts {
    worker: Arc<LocalWorker>,
    info: ProviderInfo,
    speed: f32,
    speaker_id: Option<i64>,
}

impl WorkerTts {
    pub fn new(worker: Arc<LocalWorker>, speed: f32, speaker_id: Option<i64>) -> Self {
        let hello = worker.hello();
        let model = hello
            .pointer("/tts/model")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let provider = hello
            .pointer("/tts/provider")
            .and_then(|v| v.as_str())
            .unwrap_or("piper-tts")
            .to_string();
        Self {
            worker,
            info: ProviderInfo {
                id: "piper-tts".to_string(),
                provider,
                model,
                mock: false,
                note: Some("Lokale Piper-Stimme im getrennten Sidecar (GPL-3.0-or-later, nicht gelinkt)".to_string()),
            },
            speed,
            speaker_id,
        }
    }
}

#[async_trait]
impl TtsProvider for WorkerTts {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    async fn synthesize(&self, text: &str, speed: f32) -> VoiceResult<TtsAudio> {
        let t0 = Instant::now();
        let out_path = temp_file("tts", "wav");
        let mut params = json!({
            "text": text,
            "out": out_path.to_string_lossy(),
            "speed": if speed > 0.0 { speed } else { self.speed },
        });
        if let Some(sid) = self.speaker_id {
            params["speaker_id"] = json!(sid);
        }
        let data = match self.worker.request("synthesize", params).await {
            Ok(d) => d,
            Err(e) => {
                let _ = std::fs::remove_file(&out_path);
                return Err(e);
            }
        };
        let wav_result = read_wav_mono_f32(&out_path);
        let _ = std::fs::remove_file(&out_path);
        let (samples, sr) = wav_result?;
        let duration_ms = data
            .get("duration_ms")
            .and_then(|v| v.as_f64())
            .unwrap_or(samples.len() as f64 * 1000.0 / sr.max(1) as f64);
        Ok(TtsAudio {
            samples,
            sample_rate: sr,
            provider: self.info.clone(),
            latency_ms: t0.elapsed().as_secs_f64() * 1000.0,
            duration_ms,
        })
    }
}
