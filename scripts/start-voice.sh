#!/usr/bin/env bash
# FERRUM V01 - start the local Voice Engine on Linux/macOS/cloud shells.
# Uses the same local token file as start-demo.sh (~/.ferrum/gateway-token).
# Extra arguments are passed to ferrum-voice, e.g.:
#   scripts/start-voice.sh --mock
# Environment: FERRUM_VOICE_PYTHON (venv python), FERRUM_VOICE_CONFIG (toml path),
#              FERRUM_MODELS_DIR, FERRUM_VOICE_NO_BUILD=1, FERRUM_RUNTIME_DIR.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VOICE_DIR="$ROOT/voice-engine"
RUNTIME="${FERRUM_RUNTIME_DIR:-$HOME/.ferrum}"
TOKEN_FILE="$RUNTIME/gateway-token"
LOG_DIR="$RUNTIME/logs"
VOICE_URL="http://127.0.0.1:8788"
CONFIG="${FERRUM_VOICE_CONFIG:-$VOICE_DIR/config/voice-engine.example.toml}"
VOICE_PID=""

fail() {
  printf '\nFEHLER: %s\n' "$1" >&2
  if [ -n "${2:-}" ] && [ -f "$2" ]; then
    printf '\n--- letzte Zeilen aus %s ---\n' "$2" >&2
    tail -n 20 "$2" >&2 || true
  fi
  exit 1
}

cleanup() {
  if [ -n "$VOICE_PID" ] && kill -0 "$VOICE_PID" 2>/dev/null; then
    kill "$VOICE_PID" 2>/dev/null || true
    wait "$VOICE_PID" 2>/dev/null || true
  fi
  printf '\nFERRUM Voice Engine beendet.\n'
}
on_signal() {
  trap - EXIT INT TERM
  cleanup
  exit 0
}
trap cleanup EXIT
trap on_signal INT TERM

if ! command -v cargo >/dev/null 2>&1 && [ -f "$HOME/.cargo/env" ]; then
  . "$HOME/.cargo/env"
fi
command -v curl >/dev/null 2>&1 || fail "curl fehlt. Installiere curl und starte erneut."
[ -f "$CONFIG" ] || fail "Konfiguration fehlt: $CONFIG"

mkdir -p "$RUNTIME" "$LOG_DIR"
chmod 700 "$RUNTIME" 2>/dev/null || true
if [ ! -s "$TOKEN_FILE" ] || [ "$(wc -c < "$TOKEN_FILE")" -lt 16 ]; then
  umask 077
  if command -v openssl >/dev/null 2>&1; then
    openssl rand -base64 32 | tr '+/' '-_' | tr -d '=\n' > "$TOKEN_FILE"
  else
    head -c 32 /dev/urandom | base64 | tr '+/' '-_' | tr -d '=\n' > "$TOKEN_FILE"
  fi
fi
chmod 600 "$TOKEN_FILE" 2>/dev/null || true
TOKEN="$(tr -d '\r\n' < "$TOKEN_FILE")"
[ "${#TOKEN}" -ge 16 ] || fail "Token-Datei ist leer oder zu kurz: $TOKEN_FILE"
export FERRUM_VOICE_TOKEN="$TOKEN"
export FERRUM_GATEWAY_TOKEN="$TOKEN"

if [ -z "${FERRUM_VOICE_PYTHON:-}" ]; then
  for cand in "$RUNTIME/voice-venv/bin/python" "$HOME/.ferrum/voice-venv/bin/python" "$RUNTIME/voice-venv/Scripts/python.exe"; do
    if [ -x "$cand" ]; then export FERRUM_VOICE_PYTHON="$cand"; break; fi
  done
fi

if [ "${FERRUM_VOICE_NO_BUILD:-0}" != "1" ]; then
  command -v cargo >/dev/null 2>&1 || fail "cargo fehlt. Installiere Rust von https://rustup.rs oder setze FERRUM_VOICE_NO_BUILD=1 mit fertigem Binary."
  printf 'Baue Voice Engine (Release) …\n'
  if ! (cd "$VOICE_DIR" && cargo build --release); then
    fail "cargo build --release ist fehlgeschlagen."
  fi
fi
EXE="$VOICE_DIR/target/release/ferrum-voice"
[ -x "$EXE" ] || fail "Binary fehlt: $EXE (erst bauen oder FERRUM_VOICE_NO_BUILD entfernen)"

if curl -s --max-time 1 "$VOICE_URL/health" >/dev/null 2>&1; then
  fail "Port 8788 ist bereits belegt. Beende den laufenden Voice-Engine-Prozess und starte erneut."
fi
if [ -z "${FERRUM_VOICE_PYTHON:-}" ] && [[ " $* " != *" --mock "* ]]; then
  printf 'Hinweis: FERRUM_VOICE_PYTHON nicht gesetzt; lokale STT/TTS brauchen die voice-venv.\n' >&2
fi

printf 'Starte Voice Engine auf %s …\n' "$VOICE_URL"
(
  cd "$VOICE_DIR"
  exec "$EXE" --config "$CONFIG" "$@"
) > "$LOG_DIR/voice.log" 2>&1 &
VOICE_PID=$!

READY=0
for _ in $(seq 1 120); do
  if ! kill -0 "$VOICE_PID" 2>/dev/null; then
    fail "Voice Engine ist beim Start beendet. Modellordner oder Python-Venv pruefen?" "$LOG_DIR/voice.log"
  fi
  if curl -fsS -H "Authorization: Bearer $TOKEN" "$VOICE_URL/health" >/dev/null 2>&1; then
    READY=1
    break
  fi
  sleep 0.25
done
if [ "$READY" != "1" ]; then
  fail "Voice Engine wurde nicht rechtzeitig bereit." "$LOG_DIR/voice.log"
fi

cat <<TEXT

FERRUM Voice Engine läuft.
  Health:       $VOICE_URL/health
  Oberfläche:   http://127.0.0.1:3000  (scripts/start-demo.sh in einem zweiten Terminal starten)
  Konfig:       $CONFIG
  Log:          $LOG_DIR/voice.log
  Token-Datei:  $TOKEN_FILE  (außerhalb des Repos, nicht ausgeben)

Beenden: Ctrl+C in diesem Fenster.
TEXT

while kill -0 "$VOICE_PID" 2>/dev/null; do
  sleep 0.5
done
fail "Voice Engine wurde beendet. Siehe $LOG_DIR/voice.log" "$LOG_DIR/voice.log"
