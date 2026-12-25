use ferrum_voice::audio_io::{
    build_platform_input, build_platform_output, AudioSink, FileSink, InputControl, NullSink, ToneInput, WavInput,
};
use ferrum_voice::config::EngineConfig;
use ferrum_voice::engine::{
    spawn_engine, EngineCommand, EngineDeps, EngineHandle, VoiceMode, VoiceState, VOICE_PROTO, VOICE_VERSION,
};
use ferrum_voice::error::{VoiceError, VoiceResult};
use ferrum_voice::providers::brain_http::build_configured_brain;
use ferrum_voice::providers::mock::{MockBrain, MockStt, MockTts};
use ferrum_voice::providers::router::TtsRouter;
use ferrum_voice::providers::worker::{LocalWorker, LocalWorkerOptions, WorkerStt};
use ferrum_voice::providers::{SharedBrain, SharedStt, SharedTts};
use ferrum_voice::server::{list_audio_devices_or, start_http_server};
use ferrum_voice::settings::PersistedSettings;
use ferrum_voice::speech_intel::PronDictionary;
use ferrum_voice::voice_id::VoiceIdService;
use ferrum_voice::wake_worker::{WakeWorker, WakeWorkerOptions};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};

const HELP: &str = "\
ferrum-voice V01 – lokale Sprachpipeline fuer FERRUM

Aufruf:
  ferrum-voice [OPTIONEN]

Optionen:
  --config <pfad>       TOML-Konfiguration (Standard: eingebaute Defaults = Mock)
  --mock                STT, TTS und Brain als klar gekennzeichnete Mocks (Testsignal/NullSink)
  --brain-mock          Nur das Brain als Mock (STT/TTS bleiben gemaess Konfiguration)
  --input-wav <pfad>    16-kHz-/beliebige WAV-Datei als Eingabe (Wiederholung, kein Live-Mikrofon)
  --pace-ms <n>         Tempo der WAV-Wiedergabe in ms pro 30-ms-Frame (Standard: 0 bei --once, sonst 30)
  --output-wav <pfad>   TTS-Audio in WAV schreiben (Dateisenke, live=false)
  --null-output         Ausgabe verwerfen (NullSink; kein Lautsprecher)
  --realtime-output     Ausgabe/Dateisenke in Echtzeit takten (fuer Barge-in-Messungen)
  --no-http             Keinen HTTP/SSE-Server starten
  --once                Einen Push-to-Talk-Durchlauf ausfuehren, JSON auf stdout, dann beenden
  --once-ms <n>         Aufnahmedauer bei --once mit Testsignal (Standard: 1400)
  --stdin               Steuerbefehle von stdin lesen (ptt on/off, interrupt, mode, listen, wake, status, quit)
  --list-devices        Audio-Geraete auflisten (Windows/CPAL) und beenden
  --version, --help

HTTP-Endpunkte (Loopback, Bearer-Token aus Env FERRUM_VOICE_TOKEN):
  GET  /health
  GET  /v1/voice/status
  GET  /v1/voice/performance    (V04D: Routing/VRAM/Qwen-Status)
  GET  /v1/voice/events         (SSE, proto ferrum.voice.v1)
  GET  /v1/voice/devices
  POST /v1/voice/ptt            {\"pressed\": true|false}
  POST /v1/voice/listen         {\"enabled\": true|false}
  POST /v1/voice/wake           {\"enabled\": true|false}
  POST /v1/voice/mode           {\"mode\": \"normal\"|\"gaming\"|\"offline\"}
  POST /v1/voice/interrupt
  POST /v1/voice/mute           {\"muted\": true|false}
  GET  /v1/voice/settings       (effektive + gespeicherte Einstellungen)
  POST /v1/voice/settings       (partielle Aenderung, z.B. {\"volume\": 1.0})
  GET  /v1/voice/voiceid        (Status des optionalen Stimmprofils)
  POST /v1/voice/voiceid/enroll {\"durationMs\": 6000}
  POST /v1/voice/voiceid/delete
";

#[derive(Debug, Default)]
struct Cli {
    config: Option<PathBuf>,
    mock: bool,
    brain_mock: bool,
    input_wav: Option<PathBuf>,
    output_wav: Option<PathBuf>,
    null_output: bool,
    realtime_output: bool,
    pace_ms: Option<u64>,
    no_http: bool,
    once: bool,
    once_ms: u64,
    stdin: bool,
    list_devices: bool,
    normalize_text: Option<String>,
    normalize_engine: String,
    help: bool,
    version: bool,
}

fn parse_args() -> Result<Cli, String> {
    let mut cli = Cli {
        once_ms: 1400,
        normalize_engine: "general".to_string(),
        ..Cli::default()
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut need = |flag: &str| -> Result<String, String> {
            args.next()
                .ok_or_else(|| format!("Wert fehlt fuer {flag}"))
        };
        match arg.as_str() {
            "--config" => cli.config = Some(PathBuf::from(need("--config")?)),
            "--mock" => cli.mock = true,
            "--brain-mock" => cli.brain_mock = true,
            "--input-wav" => cli.input_wav = Some(PathBuf::from(need("--input-wav")?)),
            "--output-wav" => cli.output_wav = Some(PathBuf::from(need("--output-wav")?)),
            "--null-output" => cli.null_output = true,
            "--realtime-output" => cli.realtime_output = true,
            "--pace-ms" => {
                let v = need("--pace-ms")?;
                cli.pace_ms = Some(v.parse::<u64>().map_err(|_| format!("ungueltiger Wert fuer --pace-ms: {v}"))?);
            }
            "--no-http" => cli.no_http = true,
            "--once" => cli.once = true,
            "--once-ms" => {
                let v = need("--once-ms")?;
                cli.once_ms = v.parse::<u64>().map_err(|_| format!("ungueltiger Wert fuer --once-ms: {v}"))?;
            }
            "--stdin" => cli.stdin = true,
            "--list-devices" => cli.list_devices = true,
            "--normalize-text" => cli.normalize_text = Some(need("--normalize-text")?),
            "--normalize-engine" => cli.normalize_engine = need("--normalize-engine")?,
            "--help" | "-h" => cli.help = true,
            "--version" | "-V" => cli.version = true,
            other => return Err(format!("unbekannte Option: {other}")),
        }
    }
    Ok(cli)
}

struct Providers {
    stt: SharedStt,
    tts: SharedTts,
    brain: SharedBrain,
    voice_id: Option<Arc<VoiceIdService>>,
    wake: Option<Arc<WakeWorker>>,
    _worker: Option<Arc<LocalWorker>>,
}

async fn build_providers(cfg: &EngineConfig, mock_all: bool) -> VoiceResult<Providers> {
    let stt_kind = if mock_all { "mock" } else { cfg.stt.provider.as_str() };
    let tts_kind = if mock_all { "mock" } else { cfg.tts.provider.as_str() };

    let need_stt_worker = stt_kind == "local-worker";
    let need_tts_worker = tts_kind == "local-worker";
    let mut worker_handle: Option<Arc<LocalWorker>> = None;

    let (stt, tts): (SharedStt, SharedTts) = if need_stt_worker || need_tts_worker {
        let stt_dir = if need_stt_worker { Some(cfg.stt_model_dir()) } else { None };
        let tts_dir = if need_tts_worker { Some(cfg.tts_model_dir()) } else { None };
        let models_root = cfg.models_root();
        if let Some(dir) = &stt_dir {
            if !dir.is_dir() {
                return Err(VoiceError::config(format!(
                    "STT-Modellordner fehlt: {}. Ausfuehren: python voice-engine/scripts/fetch-models.py --dir {}",
                    dir.display(),
                    models_root.display()
                )));
            }
        }
        if let Some(dir) = &tts_dir {
            if !dir.is_dir() {
                return Err(VoiceError::config(format!(
                    "TTS-Modellordner fehlt: {}. Ausfuehren: python voice-engine/scripts/fetch-models.py --dir {}",
                    dir.display(),
                    models_root.display()
                )));
            }
        }
        let python = if need_stt_worker { cfg.stt_python() } else { cfg.tts_python() };
        let script = if need_stt_worker { cfg.stt_worker_script() } else { cfg.tts_worker_script() };
        let vad_model = models_root.join("silero_vad.onnx");
        let voiceid_model = cfg.voice_id_model_path();
        let voice_profile = cfg.voice_id_profile_path();
        let opts = LocalWorkerOptions {
            python: python.clone(),
            script,
            stt_dir: stt_dir.clone(),
            tts_dir: tts_dir.clone(),
            vad_model: if vad_model.is_file() { Some(vad_model) } else { None },
            voiceid_model: Some(voiceid_model.clone()),
            voice_profile: Some(voice_profile.clone()),
            canora_dir: Some(cfg.canora_dir()),
            threads: cfg.stt.threads.max(1),
            preload: true,
        };
        eprintln!("[ferrum-voice] starte lokalen Sidecar ({python}) ...");
        let worker = LocalWorker::spawn(opts).await?;
        let hello = worker.hello();
        eprintln!(
            "[ferrum-voice] Sidecar bereit in {:.0} ms (STT: {}, TTS: {})",
            worker.startup_ms(),
            hello.pointer("/stt/model").and_then(|v| v.as_str()).unwrap_or("nicht geladen"),
            hello.pointer("/tts/model").and_then(|v| v.as_str()).unwrap_or("nicht geladen"),
        );
        let stt: SharedStt = if need_stt_worker {
            Arc::new(WorkerStt::new(worker.clone()))
        } else {
            Arc::new(MockStt::new("Wie ist der Systemstatus?"))
        };
        let tts: SharedTts = if need_tts_worker {
            // V04B/D: voice-profile and performance-profile aware router with
            // VRAM guard, Qwen3 (optional GPU), Canora and Piper fallback.
            TtsRouter::new(worker.clone(), cfg)
        } else {
            Arc::new(MockTts::new(24.0))
        };
        worker_handle = Some(worker);
        (stt, tts)
    } else {
        (
            Arc::new(MockStt::new("Wie ist der Systemstatus?")),
            Arc::new(MockTts::new(24.0)),
        )
    };

    let voice_id = worker_handle.as_ref().map(|worker| {
        VoiceIdService::new(
            worker.clone(),
            cfg.voice_id_model_path(),
            cfg.voice_id_profile_path(),
            cfg.voice_id.threshold,
            cfg.voice_id.enabled,
        )
    });
    if let Some(service) = &voice_id {
        let status = service.refresh().await;
        eprintln!(
            "[ferrum-voice] Voice-ID: verfuegbar={} eingelernt={} schwelle={:.2} ({})",
            status.available, status.enrolled, status.threshold, status.detail
        );
    }

    let wake = if mock_all || cli_mock_wake_disabled(cfg) {
        None
    } else {
        let opts = WakeWorkerOptions {
            python: cfg.wake_python(),
            script: cfg.wake_worker_script(),
            models_dir: cfg.wake_model_dir(),
            threshold: cfg.wake.effective_threshold(),
            warmup_frames: 5,
        };
        match WakeWorker::spawn(opts).await {
            Ok(worker) => {
                eprintln!(
                    "[ferrum-voice] Wake-Worker bereit in {:.0} ms: {} (Schwelle {:.2}, Modus {})",
                    worker.info().ready_ms,
                    worker.info().model,
                    worker.info().threshold,
                    cfg.wake.engine
                );
                Some(worker)
            }
            Err(err) => {
                eprintln!(
                    "[ferrum-voice] openWakeWord nicht gestartet ({}): {} – lokales STT-Gate bleibt aktiv",
                    err.code, err.message
                );
                None
            }
        }
    };

    let brain: SharedBrain = if mock_all || cfg.brain.provider == "mock" {
        Arc::new(MockBrain::new(8))
    } else {
        build_configured_brain(cfg)?
    };

    Ok(Providers {
        stt,
        tts,
        brain,
        voice_id,
        wake,
        _worker: worker_handle,
    })
}

fn cli_mock_wake_disabled(cfg: &EngineConfig) -> bool {
    cfg.wake.engine == "stt"
}

fn load_config(cli: &Cli) -> VoiceResult<EngineConfig> {
    let mut cfg = match &cli.config {
        Some(path) => EngineConfig::load(path)?,
        None => {
            let mut c = EngineConfig::default();
            c.config_dir = std::env::current_dir().ok();
            c
        }
    };
    if let Ok(python) = std::env::var("FERRUM_VOICE_PYTHON") {
        if !python.trim().is_empty() {
            cfg.stt.python = python.trim().to_string();
            cfg.tts.python = python.trim().to_string();
        }
    }
    if cli.mock {
        cfg.stt.provider = "mock".to_string();
        cfg.tts.provider = "mock".to_string();
        cfg.brain.provider = "mock".to_string();
        cfg.deterministic.enabled = false;
    } else if cli.brain_mock {
        cfg.brain.provider = "mock".to_string();
        cfg.deterministic.enabled = false;
    }
    // Apply persisted user settings (voice-settings.json) over the TOML config.
    if let Some(path) = cfg.settings_path() {
        if path.is_file() {
            let persisted = PersistedSettings::load(&path);
            persisted.apply_to_config(&mut cfg);
        }
    }
    if cfg.brain.provider == "cognitive" {
        // CA07-D2: no deterministic telemetry/gateway parallel path in cognitive mode.
        cfg.deterministic.enabled = false;
    }
    cfg.validate()?;
    Ok(cfg)
}

fn resolve_token(cfg: &EngineConfig) -> VoiceResult<String> {
    let value = std::env::var(&cfg.server.token_env).unwrap_or_default();
    let token = value.trim().to_string();
    if token.len() < 16 {
        return Err(VoiceError::config(format!(
            "Voice-Token fehlt oder ist zu kurz: Umgebungsvariable {} setzen (start-voice.ps1 erledigt das).",
            cfg.server.token_env
        )));
    }
    Ok(token)
}

fn parse_on_off(value: &str) -> Option<bool> {
    match value.trim().to_lowercase().as_str() {
        "on" | "1" | "true" | "yes" => Some(true),
        "off" | "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

async fn run_once(
    cli: &Cli,
    engine: &EngineHandle,
    wav_input: Option<Arc<WavInput>>,
    file_sink: Option<Arc<FileSink>>,
) -> i32 {
    let prior_turn = engine.status().last_metrics.map(|m| m.turn_id);
    let started = Instant::now();
    if let Err(err) = engine.ptt(true).await {
        eprintln!("[ferrum-voice] PTT-Start fehlgeschlagen: [{}] {}", err.code, err.message);
        return 1;
    }
    if let Some(wav) = &wav_input {
        let finished = wav.finished_flag();
        let deadline = Instant::now() + Duration::from_secs(120);
        while !finished.load(std::sync::atomic::Ordering::SeqCst) {
            if Instant::now() >= deadline {
                eprintln!("[ferrum-voice] WAV-Eingabe wurde nicht abgespielt (Timeout).");
                let _ = engine.shutdown().await;
                return 1;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Give the manager a moment to drain queued frames before PTT release.
        tokio::time::sleep(Duration::from_millis(20)).await;
    } else {
        tokio::time::sleep(Duration::from_millis(cli.once_ms)).await;
    }
    if let Err(err) = engine.ptt(false).await {
        eprintln!("[ferrum-voice] PTT-Stopp fehlgeschlagen: [{}] {}", err.code, err.message);
        return 1;
    }

    let deadline = Instant::now() + Duration::from_secs(180);
    let (final_status, completed) = loop {
        let status = engine.status();
        let metrics_new = status
            .last_metrics
            .as_ref()
            .map(|m| Some(m.turn_id.clone()) != prior_turn)
            .unwrap_or(false);
        let idle_state = matches!(
            status.state,
            VoiceState::Idle | VoiceState::Gaming | VoiceState::FollowUp
        );
        if metrics_new && idle_state {
            break (status, true);
        }
        if Instant::now() >= deadline {
            break (status, false);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    let mut output_saved: Option<String> = None;
    if let (Some(sink), Some(path)) = (&file_sink, &cli.output_wav) {
        match sink.save_wav(path) {
            Ok(()) => output_saved = Some(path.to_string_lossy().to_string()),
            Err(err) => {
                eprintln!("[ferrum-voice] WAV-Ausgabe nicht schreibbar: [{}] {}", err.code, err.message);
            }
        }
    }
    let metrics = final_status.last_metrics.clone();
    let success = completed
        && metrics
            .as_ref()
            .map(|m| m.outcome == "completed")
            .unwrap_or(false)
        && output_saved.as_ref().map(|_| true).unwrap_or_else(|| cli.output_wav.is_none());
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let summary = json!({
        "ok": success,
        "done": completed,
        "state": final_status.state,
        "mode": final_status.mode,
        "proto": VOICE_PROTO,
        "version": VOICE_VERSION,
        "elapsedMs": round1(elapsed_ms),
        "providers": {
            "stt": final_status.stt,
            "tts": final_status.tts,
            "brain": final_status.brain,
            "input": final_status.input,
            "output": final_status.output,
        },
        "metrics": metrics,
        "performance": final_status.performance,
        "turnCount": final_status.turn_count,
        "outputWav": output_saved,
    });
    println!("{}", serde_json::to_string_pretty(&summary).unwrap_or_else(|_| "{}".to_string()));
    engine.shutdown().await;
    if success { 0 } else { 1 }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

async fn run_server(cli: &Cli, cfg: &EngineConfig, engine: &EngineHandle, token: String, file_sink: Option<Arc<FileSink>>) -> i32 {
    let mut http_server = if cli.no_http {
        None
    } else {
        match start_http_server(&cfg.server.bind, engine.clone(), token, cfg.server.allowed_origins.clone()).await {
            Ok(server) => {
                eprintln!(
                    "[ferrum-voice] {} bereit: http://{} (proto {}, Token-Env {})",
                    VOICE_VERSION, server.addr, VOICE_PROTO, cfg.server.token_env
                );
                let status = engine.status();
                eprintln!(
                    "[ferrum-voice] STT={} (mock={}) TTS={} (mock={}) Brain={} (mock={}) Input={} (live={}) Output={} (live={})",
                    status.stt.provider, status.stt.mock,
                    status.tts.provider, status.tts.mock,
                    status.brain.provider, status.brain.mock,
                    status.input.backend, status.input.live,
                    status.output.backend, status.output.live,
                );
                Some(server)
            }
            Err(err) => {
                eprintln!("[ferrum-voice] HTTP-Server nicht gestartet: [{}] {}", err.code, err.message);
                return 1;
            }
        }
    };

    let mut exit_code = 0;
    if cli.stdin {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => { break; }
                line = lines.next_line() => {
                    match line {
                        Ok(Some(line)) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() { continue; }
                            let mut parts = trimmed.split_whitespace();
                            let cmd = parts.next().unwrap_or("").to_lowercase();
                            let arg = parts.next().unwrap_or("").to_lowercase();
                            let action: Result<(), VoiceError> = match cmd.as_str() {
                                "ptt" => match parse_on_off(&arg) {
                                    Some(true) => engine.send(EngineCommand::PttStart).await,
                                    Some(false) => engine.send(EngineCommand::PttStop).await,
                                    None => Err(VoiceError::new("invalid_command", "ptt on|off")),
                                },
                                "interrupt" => engine.interrupt().await,
                                "mode" => match VoiceMode::parse(&arg) {
                                    Some(m) => engine.set_mode(m).await,
                                    None => Err(VoiceError::new("invalid_command", "mode normal|gaming|offline")),
                                },
                                "listen" => match parse_on_off(&arg) {
                                    Some(v) => engine.set_hands_free(v).await,
                                    None => Err(VoiceError::new("invalid_command", "listen on|off")),
                                },
                                "wake" => match parse_on_off(&arg) {
                                    Some(v) => engine.set_wake_word(v).await,
                                    None => Err(VoiceError::new("invalid_command", "wake on|off")),
                                },
                                "status" => Ok(()),
                                "quit" | "exit" => { break; }
                                other => Err(VoiceError::new("invalid_command", format!("unbekannter Befehl: {other}"))),
                            };
                            match action {
                                Ok(()) => {
                                    let out = json!({"ok": true, "command": trimmed, "status": engine.status()});
                                    println!("{}", serde_json::to_string(&out).unwrap_or_else(|_| "{}".to_string()));
                                }
                                Err(err) => {
                                    let out = json!({"ok": false, "command": trimmed, "error": {"code": err.code, "message": err.message}});
                                    println!("{}", serde_json::to_string(&out).unwrap_or_else(|_| "{}".to_string()));
                                }
                            }
                        }
                        _ => break,
                    }
                }
            }
        }
    } else {
        tokio::signal::ctrl_c().await.ok();
    }

    if let (Some(sink), Some(path)) = (&file_sink, &cli.output_wav) {
        if let Err(err) = sink.save_wav(path) {
            eprintln!("[ferrum-voice] WAV-Ausgabe nicht schreibbar: [{}] {}", err.code, err.message);
            exit_code = 1;
        }
    }
    if let Some(server) = http_server.take() {
        server.shutdown().await;
    }
    engine.shutdown().await;
    exit_code
}

#[tokio::main]
async fn main() {
    let cli = match parse_args() {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("FEHLER: {msg}\n\n{HELP}");
            std::process::exit(2);
        }
    };
    if cli.help {
        print!("{HELP}");
        return;
    }
    if cli.version {
        println!("ferrum-voice {VOICE_VERSION} ({VOICE_PROTO})");
        return;
    }
    if cli.list_devices {
        let value = list_audio_devices_or();
        println!("{}", serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_string()));
        let ok = value.get("available").and_then(|v| v.as_bool()).unwrap_or(false);
        std::process::exit(if ok { 0 } else { 1 });
    }

    let cfg = match load_config(&cli) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("FEHLER [{}]: {}", err.code, err.message);
            std::process::exit(2);
        }
    };
    // V05B helper: print the spoken form for a screen text (used for the
    // before/after comparison and dictionary checks) and exit.
    if let Some(text) = &cli.normalize_text {
        let dict_path = cfg.speech_dictionary_path();
        let dict = PronDictionary::load(&dict_path);
        let plan = ferrum_voice::pronunciation::plan(
            text,
            &cli.normalize_engine,
            &dict,
            &cfg.tts.pronunciation_entries,
        );
        let out = json!({
            "ok": true,
            "engine": plan.engine,
            "dictionary": dict_path.to_string_lossy(),
            "screen": text,
            "spoken": plan.engine_text,
            "engineText": plan.engine_text,
            "fallbackText": plan.fallback_text,
            "normalized": plan.normalized,
            "ipa": plan.ipa,
            "segments": plan.segments,
            "contextLanguage": plan.context_language,
            "markersRemoved": plan.markers_removed,
            "applied": plan.applied,
            "warnings": plan.warnings,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".to_string()));
        return;
    }
    // V05B-HF01 / V06B-HF02: initialize the rotating diagnostic log before
    // providers start. FERRUM_DIAG_DIR overrides; with an explicit --config the
    // log goes next to the runtime config (`<config dir>/logs/<stem>.diag.log`)
    // so v06b sessions no longer write into the old v05b directory.
    let (diag_dir, diag_name) = if let Ok(dir) = std::env::var("FERRUM_DIAG_DIR") {
        (PathBuf::from(dir), "voice-v05b.diag.log".to_string())
    } else if let Some(cfg_path) = &cli.config {
        let dir = cfg_path
            .parent()
            .map(|p| p.join("logs"))
            .unwrap_or_else(|| PathBuf::from("logs"));
        let file = cfg_path.file_name().and_then(|s| s.to_str()).unwrap_or("voice-v05b");
        let base = file
            .strip_suffix(".runtime.toml")
            .or_else(|| file.strip_suffix(".toml"))
            .unwrap_or("voice-v05b");
        (dir, format!("{base}.diag.log"))
    } else if let Some(root) = ferrum_voice::config::test_profile_root() {
        (root.join("logs"), "voice-v05b.diag.log".to_string())
    } else {
        let dir = PathBuf::from(
            std::env::var("USERPROFILE")
                .or_else(|_| std::env::var("HOME"))
                .unwrap_or_else(|_| ".".to_string()),
        )
        .join(".ferrum")
        .join("v05b")
        .join("logs");
        (dir, "voice-v05b.diag.log".to_string())
    };
    let _ = std::fs::create_dir_all(&diag_dir);
    ferrum_voice::diag::init(diag_dir.join(diag_name));
    ferrum_voice::diag::info(
        "engine",
        &format!(
            "Start ferrum-voice {} (proto {}), config={}",
            VOICE_VERSION,
            VOICE_PROTO,
            cli.config.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "defaults".to_string())
        ),
    );

    let http_enabled = !cli.no_http && !cli.once;
    let token = if http_enabled {
        match resolve_token(&cfg) {
            Ok(t) => t,
            Err(err) => {
                eprintln!("FEHLER [{}]: {}", err.code, err.message);
                std::process::exit(2);
            }
        }
    } else {
        String::new()
    };

    let providers = match build_providers(&cfg, cli.mock).await {
        Ok(p) => p,
        Err(err) => {
            eprintln!("FEHLER [{}]: {}", err.code, err.message);
            std::process::exit(2);
        }
    };
    // V05B: warm persistent streaming TTS worker (Pocket TTS) before the first turn.
    if let Err(err) = providers.tts.warmup().await {
        eprintln!("[ferrum-voice] TTS-Warmup: [{}] {}", err.code, err.message);
    }
    if let Some(perf) = providers.tts.performance() {
        if let Some(loaded) = perf.get("pocketLoaded").and_then(|v| v.as_bool()) {
            if loaded {
                eprintln!(
                    "[ferrum-voice] Pocket-TTS-Worker warm: Stimme={} Protokoll={}",
                    perf.get("pocketVoice").and_then(|v| v.as_str()).unwrap_or("?"),
                    perf.get("pocketProtocol").and_then(|v| v.as_str()).unwrap_or("?")
                );
            }
        }
    }

    let (input, wav_input): (Arc<dyn InputControl>, Option<Arc<WavInput>>) = if let Some(path) = &cli.input_wav {
        let pace = cli.pace_ms.unwrap_or(if cli.once { 0 } else { 30 });
        match WavInput::load(path, cfg.audio.frame_ms, pace) {
            Ok(w) => {
                let arc = Arc::new(w);
                (arc.clone(), Some(arc))
            }
            Err(err) => {
                eprintln!("FEHLER [{}]: {}", err.code, err.message);
                std::process::exit(2);
            }
        }
    } else if cli.mock {
        (Arc::new(ToneInput::new()), None)
    } else {
        match build_platform_input(&cfg.audio.input_device) {
            Ok(i) => (i, None),
            Err(err) => {
                eprintln!("FEHLER [{}]: {}", err.code, err.message);
                std::process::exit(2);
            }
        }
    };

    let realtime_default = !cli.once && !cli.no_http;
    let realtime = cli.realtime_output || realtime_default;
    let (sink, file_sink): (Arc<dyn AudioSink>, Option<Arc<FileSink>>) = if let Some(path) = &cli.output_wav {
        let _ = path;
        let fs = Arc::new(FileSink::new(realtime));
        (fs.clone(), Some(fs))
    } else if cli.null_output || cli.mock {
        (Arc::new(NullSink::new(realtime)), None)
    } else {
        match build_platform_output(&cfg.audio.output_device) {
            Ok(o) => (o, None),
            Err(err) => {
                eprintln!("FEHLER [{}]: {}", err.code, err.message);
                std::process::exit(2);
            }
        }
    };

    let deps = EngineDeps {
        stt: providers.stt.clone(),
        tts: providers.tts.clone(),
        brain: providers.brain.clone(),
        sink,
        input,
        wake: providers.wake.clone(),
        voice_id: providers.voice_id.clone(),
    };
    let engine = spawn_engine(cfg.clone(), deps);

    let exit_code = if cli.once {
        run_once(&cli, &engine, wav_input, file_sink).await
    } else {
        run_server(&cli, &cfg, &engine, token, file_sink).await
    };
    let _ = providers.tts.shutdown().await;
    drop(providers);
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}
