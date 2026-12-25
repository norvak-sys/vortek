# FERRUM Voice Engine (V01)

Lokale, modulare Sprachpipeline fuer FERRUM: **Mikrofon → VAD/PTT/Wake-Gate → STT → JARVIS Brain → TTS → Audioausgabe**.
Rust-Binary `ferrum-voice` (Crate `voice-engine/`, unabhaengig vom Gateway), HTTP/SSE auf `127.0.0.1:8788`.
Kein Cloud-Dienst, kein API-Key, keine Modellgewichte im Repo.

## Aufbau

| Pfad | Inhalt |
| --- | --- |
| `src/engine.rs` | Zustandsmaschine (`idle`, `listening`, `thinking`, `speaking`, `interrupted`, `offline`, `gaming`), PTT, Hands-free-VAD, Wake-Gate, Satz-Chunker, Streaming-TTS, Barge-in, Interrupt-Hold, Metriken, Events |
| `src/audio.rs`, `src/vad.rs`, `src/wake.rs` | Audioanalyse (Pegel, RMS dBFS, Bass/Mid/Treble, 24 Frequenzbaender), adaptiver Energy-VAD, Wake-Phrasen-Gate |
| `src/audio_io.rs` | Abstraktionen fuer Eingabe/Ausgabe: `ManualInput`, `WavInput`, `ToneInput` (synthetisch), `FileSink`, `NullSink`, CPAL/WASAPI (Windows) |
| `src/providers/` | austauschbare Provider: `mock` (`mock-stt`, `mock-tts`, `mock-brain`), `local-worker` (Python-Sidecar), `brain_http` (JARVIS/Gateway) |
| `sidecars/local_voice.py` | JSON-Lines-Sidecar fuer sherpa-onnx STT (Deutsch) und Piper TTS (`de_DE-thorsten-medium`), optionaler VAD-Scan |
| `src/server.rs` | Axum-HTTP/SSE, Bearer-Token, Loopback/CORS, Geraeteabfrage |
| `src/main.rs` | CLI, Einzeldurchgang `--once`, Server, `--stdin`-Steuerung |
| `models/manifest.json`, `scripts/fetch-models.py` | gepinnte Modellversionen, URLs und SHA-256; Download nur nach `~/.ferrum/models/v01` (ausserhalb des Repos) |
| `config/voice-engine.example.toml` | Beispielkonfiguration (Audio, VAD, STT, TTS, Brain, Voice) |
| `tests/` | 42 Rust-Tests (Pipeline, Audio-IO, CLI, HTTP/SSE, Brain-Adapter) |

## Schnellstart (Windows)

```powershell
# einmalig: Python-Umgebung und Modelle ausserhalb des Repos
py -3.12 -m venv "$env:USERPROFILE\.ferrum\voice-venv"
& "$env:USERPROFILE\.ferrum\voice-venv\Scripts\python.exe" -m pip install -r voice-engine\requirements.txt
python voice-engine\scripts\fetch-models.py --dir "$env:USERPROFILE\.ferrum\models\v01"

# Demo und Voice Engine in zwei PowerShell-Fenstern
powershell -ExecutionPolicy Bypass -File scripts\start-demo.ps1
powershell -ExecutionPolicy Bypass -File scripts\start-voice.ps1
```

`start-voice.ps1` nutzt dieselbe lokale Token-Datei wie `start-demo.ps1` (`%USERPROFILE%\.ferrum\gateway-token`) und setzt `FERRUM_VOICE_TOKEN` sowie `FERRUM_GATEWAY_TOKEN`. Token werden nie ausgegeben oder ins Repo geschrieben.
Geraetewahl: `powershell -ExecutionPolicy Bypass -File scripts\start-voice.ps1 -ListDevices` listet CPAL/WASAPI-Geraete; `-InputDevice "<Name>"` / `-OutputDevice "<Name>"` schreiben eine lokale Konfiguration `%USERPROFILE%\.ferrum\voice-engine.local.toml` und starten damit.

Linux/Cloud (ohne Audiohardware):

```bash
scripts/start-voice.sh --mock
# oder mit echter STT/TTS und WAV-Datei:
cargo run --release --manifest-path voice-engine/Cargo.toml -- --config voice-engine/config/voice-engine.example.toml \
  --input-wav /pfad/de.wav --output-wav /tmp/out.wav --null-output --once
```

## CLI (Auszug)

```
--config <toml>      Konfiguration (Standard: Mock-Defaults)
--mock               STT, TTS, Brain als klar gekennzeichnete Mocks
--brain-mock         nur Brain als Mock
--input-wav <wav>    WAV-Datei als Eingabe (live=false)
--output-wav <wav>   TTS-Audio in WAV schreiben (live=false)
--null-output        Ausgabe verwerfen
--realtime-output    Datei-/Nullsenke in Echtzeit takten (Barge-in-Messung)
--once               ein PTT-Durchlauf, JSON auf stdout, Ende
--stdin              Steuerbefehle (ptt on/off, interrupt, mode, listen, wake, status, quit)
--list-devices       Audiogeraete auflisten (Windows/CPAL)
--no-http            keinen HTTP/SSE-Server starten
```

## HTTP/SSE

Bind `127.0.0.1:8788`, `Authorization: Bearer <FERRUM_VOICE_TOKEN>` auf allen Routen.
Endpunkte: `GET /health`, `GET /v1/voice/status`, `GET /v1/voice/events` (SSE), `GET /v1/voice/devices`,
`POST /v1/voice/ptt {pressed}`, `POST /v1/voice/listen {enabled}`, `POST /v1/voice/wake {enabled}`,
`POST /v1/voice/mode {mode}`, `POST /v1/voice/interrupt`.
Vollstaendiger Vertrag: [`contracts/ferrum.voice.v1.json`](../contracts/ferrum.voice.v1.json); Integrationshinweise: `docs/v01/CODEX_SCHNITTSTELLE.md` (internal document).

## Provider

- **STT**: `sherpa-onnx` 2.0.4, Offline-Transducer `sherpa-onnx-nemo-transducer-stt_de_fastconformer_hybrid_large_pc-int8` (Apache-2.0-Runtime, Modelllizenz in `models/manifest.json` dokumentiert).
- **TTS**: `piper-tts` 1.9.2 (`OHF-Voice/piper1-gpl`, GPL-3.0-or-later) als getrennter Python-Sidecar-Prozess, Stimme `de_DE-thorsten-medium`.
- **VAD**: adaptiver Energy-VAD in Rust (realtime); Silero-VAD-Modell optional als Datei-Referenz ueber `vad_scan` im Sidecar, nicht im Live-Pfad.
- **Wake-Word**: optionales lokales STT-Gate auf konfigurierte Phrasen (`wake_phrases`); kein openWakeWord eingebunden.
- **Brain**: `jarvis` (Standard, ueber den lokalen Gateway-Adapter), `gateway` (direkter Chat) oder `mock` (`mock-brain`, deterministisch).

## Tests

```bash
cd voice-engine && cargo test --quiet          # 42 Rust-Tests
node --test prototype/tests/*.test.mjs         # 14 UI-/Bridge-Tests (Lattice + SSE-Bridge)
python3 scripts/e01_contract_check.py          # 30/30 Integrationsvertrag unveraendert
```

Wichtig: Ohne Windows-Hardware sind CPAL-Mikrofon/Lautsprecher nicht end-to-end geprueft; dafuer existiert
`docs/v01/WINDOWS_VALIDIERUNG.md` (internal document).
