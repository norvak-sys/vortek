#!/usr/bin/env bash
# FERRUM gateway smoke test for Linux/macOS/cloud.
set -euo pipefail
cd "$(dirname "$0")/.."

export FERRUM_GATEWAY_TOKEN="dev-only-token"
cargo build --release
./target/release/ferrum-gateway --config config/ferrum-gateway.example.toml &
pid=$!
trap 'kill "$pid" 2>/dev/null || true' EXIT

for _ in $(seq 1 50); do
  if curl -fsS -H "Authorization: Bearer $FERRUM_GATEWAY_TOKEN" \
    http://127.0.0.1:8787/health >/dev/null; then
    break
  fi
  sleep 0.1
done

echo
echo "1) Request without token (expect 401):"
curl -sS -i -X POST http://127.0.0.1:8787/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"ferrum-mock-1","messages":[{"role":"user","content":"Hallo"}]}' | head -20

echo
echo "2) Request with token, non-streaming (expect 200):"
curl -sS -i -X POST http://127.0.0.1:8787/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $FERRUM_GATEWAY_TOKEN" \
  -d '{"model":"ferrum-mock-1","messages":[{"role":"user","content":"Hallo"}]}' | head -20

echo
echo "3) Request with token, streaming (expect SSE data lines):"
curl -sS -N -X POST http://127.0.0.1:8787/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $FERRUM_GATEWAY_TOKEN" \
  -d '{"model":"ferrum-mock-1","messages":[{"role":"user","content":"Hallo"}],"stream":true}' | head -20
