// FERRUM U01 prototype · synthetic signed telemetry
// ECDSA P-256 + SHA-256 via WebCrypto. Demo-only ephemeral key generated in this tab.

export const TTL_MS = 5000;
export const MAX_FUTURE_SKEW_MS = 1000;
export const SCHEMA = 'ferrum.telemetry.v1';
export const ALG = 'ECDSA-P256-SHA256';
export const SOURCE = 'ferrum-core-demo';

const encoder = new TextEncoder();

export function canonicalJSON(value) {
  if (value === null || typeof value !== 'object') return JSON.stringify(value);
  if (Array.isArray(value)) return '[' + value.map(canonicalJSON).join(',') + ']';
  const keys = Object.keys(value).filter((k) => value[k] !== undefined).sort();
  return '{' + keys.map((k) => JSON.stringify(k) + ':' + canonicalJSON(value[k])).join(',') + '}';
}

function toBase64(bytes) {
  let binary = '';
  for (const b of bytes) binary += String.fromCharCode(b);
  return btoa(binary);
}

function fromBase64(text) {
  const binary = atob(text);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

function toHex(buffer) {
  return [...new Uint8Array(buffer)].map((b) => b.toString(16).padStart(2, '0')).join('');
}

const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));
const round1 = (v) => Math.round(v * 10) / 10;
const rand = (lo, hi) => lo + Math.random() * (hi - lo);

function unsignedPart(envelope) {
  const { sig: _sig, ...unsigned } = envelope;
  return unsigned;
}

/** Generates synthetic core telemetry and signs each packet with an ephemeral P-256 key. */
export class SyntheticCoreBus {
  constructor() {
    this.privateKey = null;
    this.publicKey = null;
    this.fingerprint = null;
    this.seq = 0;
    this.state = {
      cpuLoadPct: 34,
      gpuLoadPct: 27,
      vramUsedGb: 4.4,
      ramUsedGb: 11.3,
      cpuTempC: 54,
      gpuTempC: 46,
      airflowMode: 'Auto',
      airflowTempC: 29,
      gamingState: 'Bereit',
    };
    this.airflowModes = ['Auto', 'Silent', 'Boost'];
    this.gamingModes = ['Bereit', 'Fokus'];
  }

  async init() {
    if (!globalThis.crypto?.subtle) throw new Error('WebCrypto (crypto.subtle) ist nicht verfügbar');
    const pair = await crypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify']);
    this.privateKey = pair.privateKey;
    this.publicKey = pair.publicKey;
    const jwk = await crypto.subtle.exportKey('jwk', this.publicKey);
    const digest = await crypto.subtle.digest('SHA-256', encoder.encode(`${jwk.x}.${jwk.y}`));
    this.fingerprint = toHex(digest).slice(0, 16);
  }

  _stepState() {
    const s = this.state;
    s.cpuLoadPct = clamp(s.cpuLoadPct + rand(-5, 5), 21, 58);
    s.gpuLoadPct = clamp(s.gpuLoadPct + rand(-6, 6), 14, 66);
    s.vramUsedGb = clamp(s.vramUsedGb + rand(-0.18, 0.18), 3.1, 6.3);
    s.ramUsedGb = clamp(s.ramUsedGb + rand(-0.12, 0.12), 10.3, 12.9);
    s.cpuTempC = clamp(s.cpuTempC + rand(-1.4, 1.4) + (s.cpuLoadPct - 36) * 0.015, 42, 74);
    s.gpuTempC = clamp(s.gpuTempC + rand(-1.6, 1.6) + (s.gpuLoadPct - 32) * 0.012, 37, 72);
    s.airflowTempC = clamp(s.airflowTempC + rand(-0.4, 0.4), 25, 35);
  }

  /** Current state as a payload object (also used for immediate UI preview after an approved demo action). */
  preview() {
    const s = this.state;
    let airflowRpm;
    if (s.airflowMode === 'Silent') airflowRpm = clamp(860 + (s.cpuTempC - 50) * 3, 760, 960);
    else if (s.airflowMode === 'Boost') airflowRpm = clamp(1520 + rand(-40, 40), 1400, 1760);
    else airflowRpm = clamp(1080 + (s.cpuTempC - 52) * 9, 940, 1320);

    return {
      cpuLoadPct: round1(s.cpuLoadPct),
      gpuLoadPct: round1(s.gpuLoadPct),
      vramUsedGb: round1(s.vramUsedGb),
      vramTotalGb: 10,
      vramLoadPct: round1((s.vramUsedGb / 10) * 100),
      ramUsedGb: round1(s.ramUsedGb),
      ramTotalGb: 32,
      ramLoadPct: round1((s.ramUsedGb / 32) * 100),
      cpuTempC: round1(s.cpuTempC),
      gpuTempC: round1(s.gpuTempC),
      airflowMode: s.airflowMode,
      airflowRpm: Math.round(airflowRpm),
      airflowLoadPct: round1(((airflowRpm - 700) / 1100) * 100),
      airflowTempC: round1(s.airflowTempC),
      gamingState: s.gamingState,
      fpsCap: 144,
      securityState: 'J04-Prüfung aktiv (Konzept)',
      wallpaperState: 'Verbunden (Demo)',
      naveeState: 'Nicht verbunden',
      embeddedState: 'Demo synchron',
    };
  }

  tickPayload() {
    this._stepState();
    return this.preview();
  }

  async _sign(unsigned) {
    const signature = await crypto.subtle.sign({ name: 'ECDSA', hash: 'SHA-256' }, this.privateKey, encoder.encode(canonicalJSON(unsigned)));
    return { ...unsigned, sig: toBase64(new Uint8Array(signature)) };
  }

  /** Creates and signs the next packet. `ts` override exists only for the expiry test. */
  async createSigned(payload, tsOverride = null) {
    this.seq += 1;
    const unsigned = {
      schema: SCHEMA,
      source: SOURCE,
      alg: ALG,
      keyId: this.fingerprint,
      seq: this.seq,
      ts: tsOverride === null ? Date.now() : tsOverride,
      ttlMs: TTL_MS,
      nonce: crypto.randomUUID(),
      payload,
    };
    return this._sign(unsigned);
  }

  async nextValid() {
    return this.createSigned(this.tickPayload());
  }

  /** Validly signed packet whose timestamp is already older than its TTL. */
  async createStale() {
    return this.createSigned(this.tickPayload(), Date.now() - TTL_MS - 2500);
  }

  /** Clone of a captured packet with a modified payload and the original signature. */
  createTampered(envelope) {
    const copy = JSON.parse(JSON.stringify(envelope));
    copy.payload.gpuLoadPct = round1(clamp(copy.payload.gpuLoadPct + 23, 0, 100));
    copy.payload.airflowMode = 'Manipuliert';
    copy.payload.gamingState = 'Manipuliert';
    return copy;
  }

  createReplay(envelope) {
    return JSON.parse(JSON.stringify(envelope));
  }

  setAirflowMode(mode) {
    if (!this.airflowModes.includes(mode)) throw new Error(`Unbekannter Airflow-Modus: ${mode}`);
    this.state.airflowMode = mode;
    return this.preview();
  }

  setGamingState(mode) {
    if (!this.gamingModes.includes(mode)) throw new Error(`Unbekanntes Gaming-Profil: ${mode}`);
    this.state.gamingState = mode;
    return this.preview();
  }
}

/**
 * Demo verifier. In production the public key is pinned (Ferrum Core / J04); here the key pair
 * is generated in-memory by the same page, which demonstrates the checks but not key distribution.
 */
export class EnvelopeVerifier {
  constructor({ publicKey, fingerprint, ttlMs = TTL_MS, maxFutureSkewMs = MAX_FUTURE_SKEW_MS }) {
    this.publicKey = publicKey;
    this.fingerprint = fingerprint;
    this.ttlMs = ttlMs;
    this.maxFutureSkewMs = maxFutureSkewMs;
    this.lastAcceptedSeq = 0;
  }

  _reject(reason, detail, ageMs = null) {
    return { ok: false, reason, detail, ageMs };
  }

  async verify(envelope) {
    if (!envelope || typeof envelope !== 'object') return this._reject('SCHEMA UNGÜLTIG', 'Kein Paketobjekt.');
    const schemaOk =
      envelope.schema === SCHEMA &&
      envelope.source === SOURCE &&
      envelope.alg === ALG &&
      envelope.keyId === this.fingerprint &&
      Number.isInteger(envelope.seq) && envelope.seq > 0 &&
      Number.isFinite(envelope.ts) &&
      envelope.ttlMs === this.ttlMs &&
      typeof envelope.nonce === 'string' && envelope.nonce.length >= 8 &&
      typeof envelope.sig === 'string' &&
      envelope.payload && typeof envelope.payload === 'object' &&
      Number.isFinite(envelope.payload.cpuLoadPct) &&
      Number.isFinite(envelope.payload.gpuLoadPct);
    if (!schemaOk) return this._reject('SCHEMA UNGÜLTIG', 'Pflichtfelder, Algorithmus, Schlüssel-ID oder TTL stimmen nicht.');

    const ageMs = Date.now() - envelope.ts;
    if (ageMs < -this.maxFutureSkewMs) {
      return this._reject('ZEITSTEMPEL UNGÜLTIG', 'Zeitstempel liegt mehr als 1 s in der Zukunft.', ageMs);
    }
    if (ageMs > envelope.ttlMs) {
      return this._reject('TTL ABGELAUFEN', `Paket ist ${Math.round(ageMs)} ms alt (TTL ${envelope.ttlMs} ms).`, ageMs);
    }

    let valid = false;
    try {
      valid = await crypto.subtle.verify(
        { name: 'ECDSA', hash: 'SHA-256' },
        this.publicKey,
        fromBase64(envelope.sig),
        encoder.encode(canonicalJSON(unsignedPart(envelope))),
      );
    } catch {
      valid = false;
    }
    if (!valid) return this._reject('SIGNATUR UNGÜLTIG', 'Payload oder Signatur wurden verändert.', ageMs);

    if (envelope.seq <= this.lastAcceptedSeq) {
      return this._reject('REPLAY ERKANNT', `Sequenz ${envelope.seq} ≤ zuletzt akzeptierter Sequenz ${this.lastAcceptedSeq}.`, ageMs);
    }

    this.lastAcceptedSeq = envelope.seq;
    return {
      ok: true,
      reason: 'GÜLTIG',
      detail: `Signatur, TTL und Sequenz geprüft. Alter bei der Prüfung: ${Math.max(0, Math.round(ageMs))} ms.`,
      ageMs,
      seq: envelope.seq,
    };
  }
}
