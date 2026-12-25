#!/usr/bin/env bash
# FERRUM U04 · one-command offline demo for Linux/macOS/cloud.
# Builds the gateway, creates a local token outside the repo, serves the UI,
# checks both health points and opens the browser.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FERRUM="$ROOT/ferrum-core"
PROTOTYPE="$ROOT/prototype"
RUNTIME="${FERRUM_RUNTIME_DIR:-$HOME/.ferrum}"
TOKEN_FILE="$RUNTIME/gateway-token"
UI_DIR="$RUNTIME/demo-web"
CONFIG_FILE="$UI_DIR/ui-config.js"
LOG_DIR="$RUNTIME/logs"
GATEWAY_URL="http://127.0.0.1:8787"
UI_URL="http://127.0.0.1:3000"

GATEWAY_PID=""
WEB_PID=""

fail() {
  printf '\nFEHLER: %s\n' "$1" >&2
  if [ -n "${2:-}" ] && [ -f "$2" ]; then
    printf '\n--- letzte Zeilen aus %s ---\n' "$2" >&2
    tail -n 20 "$2" >&2 || true
  fi
  exit 1
}

cleanup() {
  trap - EXIT INT TERM
  if [ -n "$WEB_PID" ] && kill -0 "$WEB_PID" 2>/dev/null; then
    kill "$WEB_PID" 2>/dev/null || true
    wait "$WEB_PID" 2>/dev/null || true
  fi
  if [ -n "$GATEWAY_PID" ] && kill -0 "$GATEWAY_PID" 2>/dev/null; then
    kill "$GATEWAY_PID" 2>/dev/null || true
    wait "$GATEWAY_PID" 2>/dev/null || true
  fi
  printf '\nFERRUM-Demo beendet.\n'
}
trap cleanup EXIT INT TERM

if ! command -v cargo >/dev/null 2>&1 && [ -f "$HOME/.cargo/env" ]; then
  # Cloud and fresh Linux shells often have Rust installed but not on PATH.
  . "$HOME/.cargo/env"
fi
command -v cargo >/dev/null 2>&1 || fail "cargo fehlt. Installiere Rust von https://rustup.rs und öffne das Terminal neu."
command -v python3 >/dev/null 2>&1 || fail "python3 fehlt. Installiere Python 3 und starte erneut."
command -v curl >/dev/null 2>&1 || fail "curl fehlt. Installiere curl und starte erneut."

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

rm -rf "$UI_DIR"
mkdir -p "$UI_DIR"
cp -R "$PROTOTYPE/." "$UI_DIR/"
cat > "$CONFIG_FILE" <<JSON
window.__FERRUM_CONFIG__ = {
  gatewayUrl: "$GATEWAY_URL",
  token: "$TOKEN",
  model: "ferrum-mock-1",
  requestTimeoutMs: 30000,
  configPath: "$CONFIG_FILE"
};
JSON
chmod 600 "$CONFIG_FILE" 2>/dev/null || true

printf 'Baue Gateway (Release) …\n'
if ! (cd "$FERRUM" && cargo build --release); then
  fail "cargo build --release ist fehlgeschlagen."
fi

if curl -s --max-time 1 "$GATEWAY_URL/health" >/dev/null 2>&1; then
  fail "Port 8787 ist bereits belegt. Beende den laufenden Gateway-Prozess und starte erneut."
fi
if curl -s --max-time 1 "$UI_URL/" >/dev/null 2>&1; then
  fail "Port 3000 ist bereits belegt. Beende den laufenden Dateiserver und starte erneut."
fi

printf 'Starte Gateway auf %s …\n' "$GATEWAY_URL"
(
  cd "$FERRUM"
  export FERRUM_GATEWAY_TOKEN="$TOKEN"
  exec ./target/release/ferrum-gateway --config config/ferrum-gateway.example.toml
) > "$LOG_DIR/gateway.log" 2>&1 &
GATEWAY_PID=$!

READY=0
for _ in $(seq 1 100); do
  if ! kill -0 "$GATEWAY_PID" 2>/dev/null; then
    fail "Gateway ist beim Start beendet. Port 8787 belegt oder Konfiguration fehlerhaft?" "$LOG_DIR/gateway.log"
  fi
  if curl -fsS -H "Authorization: Bearer $TOKEN" "$GATEWAY_URL/health" >/dev/null 2>&1; then
    READY=1
    break
  fi
  sleep 0.1
done
[ "$READY" = "1" ] || fail "Gateway wurde nicht rechtzeitig bereit. Port 8787 belegt?" "$LOG_DIR/gateway.log"

printf 'Starte Oberfläche auf %s …\n' "$UI_URL"
python3 -m http.server 3000 --bind 127.0.0.1 --directory "$UI_DIR" > "$LOG_DIR/web.log" 2>&1 &
WEB_PID=$!

WEB_READY=0
for _ in $(seq 1 50); do
  if ! kill -0 "$WEB_PID" 2>/dev/null; then
    fail "Dateiserver ist beendet. Port 3000 belegt?" "$LOG_DIR/web.log"
  fi
  if curl -fsS "$UI_URL/" >/dev/null 2>&1; then
    WEB_READY=1
    break
  fi
  sleep 0.1
done
[ "$WEB_READY" = "1" ] || fail "Oberfläche wurde nicht rechtzeitig bereit. Port 3000 belegt?" "$LOG_DIR/web.log"

if [ "${FERRUM_NO_BROWSER:-0}" != "1" ]; then
  if command -v xdg-open >/dev/null 2>&1; then
    xdg-open "$UI_URL" >/dev/null 2>&1 || true
  elif command -v open >/dev/null 2>&1; then
    open "$UI_URL" >/dev/null 2>&1 || true
  else
    printf 'Öffne im Browser: %s\n' "$UI_URL"
  fi
fi

cat <<TEXT

FERRUM-Demo läuft.
  Oberfläche:   $UI_URL
  Gateway:      $GATEWAY_URL
  Token-Datei:  $TOKEN_FILE  (außerhalb des Repos, nicht ausgeben)
  UI-Konfig:    $CONFIG_FILE
  Logs:         $LOG_DIR

Beenden: Ctrl+C in diesem Fenster.
TEXT

while kill -0 "$GATEWAY_PID" 2>/dev/null && kill -0 "$WEB_PID" 2>/dev/null; do
  sleep 1
done
