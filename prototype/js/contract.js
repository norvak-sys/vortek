// FERRUM E01-A · integration contract v1 client helpers
// Mirrors contracts/ferrum.integration.v1.json. No network access.

export const PROTO = 'ferrum.integration.v1';
export const CONTRACT_RELEASE = '1.0.0';
export const TELEMETRY_SCHEMA = 'ferrum.telemetry.snapshot.v1';
export const JARVIS_PROTOCOL = 'e01b-stdio/1';

export const ASSISTANT_STATES = {
  idle: { label: 'Bereit', code: 'IDLE' },
  listening: { label: 'Hört zu', code: 'LISTENING' },
  thinking: { label: 'Denkt nach', code: 'THINKING' },
  tool: { label: 'Werkzeug', code: 'TOOL' },
  speaking: { label: 'Spricht', code: 'SPEAKING' },
  follow_up: { label: 'Folgefrage möglich', code: 'FOLLOW_UP' },
  muted: { label: 'Stummgeschaltet', code: 'MUTED' },
  approval: { label: 'Freigabe', code: 'APPROVAL' },
  success: { label: 'Erfolg', code: 'SUCCESS' },
  error: { label: 'Fehler', code: 'ERROR' },
  offline: { label: 'Offline', code: 'OFFLINE' },
  interrupted: { label: 'Unterbrochen', code: 'INTERRUPTED' },
  gaming: { label: 'Gaming', code: 'GAMING' },
};

export const CONNECTION_LABELS = {
  connecting: 'prüft …',
  connected: 'verbunden',
  degraded: 'eingeschränkt',
  disconnected: 'getrennt',
  demo: 'Demo-Betrieb',
  offline: 'offline',
};

export const TRUST_VALUES = ['demo-synthetic', 'jarvis-awareness', 'j04sig2-signed'];

export function makeTurnId(prefix = 'turn') {
  const rand = Math.random().toString(36).slice(2, 7);
  return `${prefix}-${Date.now().toString(36)}-${rand}`;
}

/** Validates a contract envelope. Returns { ok, code?, error? }. */
export function validateEnvelope(value) {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    return { ok: false, code: 'invalid_request', error: 'keine Nachricht' };
  }
  if (typeof value.proto !== 'string' || !value.proto) {
    return { ok: false, code: 'contract_unsupported', error: 'proto fehlt' };
  }
  if (value.proto !== PROTO) {
    return { ok: false, code: 'contract_unsupported', error: `unbekannter Vertrag: ${value.proto}` };
  }
  if (typeof value.type !== 'string' || !value.type) {
    return { ok: false, code: 'invalid_request', error: 'type fehlt' };
  }
  if (typeof value.id !== 'string' || !value.id) {
    return { ok: false, code: 'invalid_request', error: 'id fehlt' };
  }
  if (typeof value.ts !== 'number' || !Number.isFinite(value.ts)) {
    return { ok: false, code: 'invalid_request', error: 'ts fehlt' };
  }
  if (typeof value.source !== 'string' || !value.source) {
    return { ok: false, code: 'invalid_request', error: 'source fehlt' };
  }
  if (!value.data || typeof value.data !== 'object' || Array.isArray(value.data)) {
    return { ok: false, code: 'invalid_request', error: 'data fehlt' };
  }
  return { ok: true };
}

/** Validates a telemetry snapshot before it may be shown as live. */
export function validateTelemetrySnapshot(snapshot) {
  if (!snapshot || typeof snapshot !== 'object') {
    return { ok: false, code: 'invalid_request', error: 'Snapshot fehlt' };
  }
  if (snapshot.schema !== TELEMETRY_SCHEMA) {
    return { ok: false, code: 'contract_unsupported', error: `unbekanntes Schema: ${snapshot.schema}` };
  }
  if (!TRUST_VALUES.includes(snapshot.trust)) {
    return { ok: false, code: 'invalid_request', error: `unbekannte Herkunft: ${snapshot.trust}` };
  }
  if (typeof snapshot.live !== 'boolean') {
    return { ok: false, code: 'invalid_request', error: 'live fehlt' };
  }
  if (snapshot.live && snapshot.trust === 'demo-synthetic') {
    return { ok: false, code: 'invalid_request', error: 'Demo-Daten dürfen nicht als live gelten' };
  }
  if (snapshot.source === 'ferrum-core-demo' && snapshot.live) {
    return { ok: false, code: 'invalid_request', error: 'Demo-Quelle darf nicht live sein' };
  }
  if (!snapshot.values || typeof snapshot.values !== 'object') {
    return { ok: false, code: 'invalid_request', error: 'values fehlt' };
  }
  if (typeof snapshot.observedAt !== 'number' || !Number.isFinite(snapshot.observedAt)) {
    return { ok: false, code: 'invalid_request', error: 'observedAt fehlt' };
  }
  if (typeof snapshot.staleAfterMs !== 'number' || snapshot.staleAfterMs <= 0) {
    return { ok: false, code: 'invalid_request', error: 'staleAfterMs fehlt' };
  }
  return { ok: true };
}
