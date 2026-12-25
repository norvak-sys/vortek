// FERRUM V03 · Tidal Lattice core logic
// Pure functions (no DOM, no network) that map real Voice Engine states,
// render profiles and real audio analysis frames onto the Tidal Lattice renderer.
// Node-testable.

export const VOICE_STATES = [
  'idle',
  'listening',
  'thinking',
  'speaking',
  'follow_up',
  'interrupted',
  'muted',
  'offline',
  'gaming',
];

export const VOICE_STATE_META = {
  idle: { label: 'Bereit', code: 'IDLE' },
  listening: { label: 'Hört zu', code: 'LISTENING' },
  thinking: { label: 'Denkt nach', code: 'THINKING' },
  speaking: { label: 'Spricht', code: 'SPEAKING' },
  follow_up: { label: 'Folgefrage möglich', code: 'FOLLOW_UP' },
  interrupted: { label: 'Unterbrochen', code: 'INTERRUPTED' },
  muted: { label: 'Stummgeschaltet', code: 'MUTED' },
  offline: { label: 'Offline', code: 'OFFLINE' },
  gaming: { label: 'Gaming', code: 'GAMING' },
};

export const RENDER_PROFILES = {
  performance: {
    label: 'Performance',
    description: '60 FPS bei sichtbarer Darstellung, unabhängig vom Fensterfokus',
    defaultFps: 60,
  },
  balanced: {
    label: 'Balanced',
    description: 'Adaptive 30–60 FPS (aktiv 60, ruhend 30)',
    minFps: 30,
    maxFps: 60,
  },
  eco: {
    label: 'ECO',
    description: '15 FPS mit reduzierten Effekten',
    defaultFps: 15,
  },
  gaming: {
    label: 'Gaming',
    description: '15–30 FPS oder pausierte Darstellung',
    minFps: 15,
    maxFps: 30,
  },
  custom: {
    label: 'Custom',
    description: 'Benutzerdefinierte FPS-Grenze',
  },
};

export const RENDER_PROFILE_KEYS = Object.keys(RENDER_PROFILES);
export const DEFAULT_RENDER_PROFILE = 'performance';
export const GAMING_FPS_OPTIONS = [15, 24, 30, 0];
export const DEFAULT_GAMING_FPS = 24;
export const DEFAULT_CUSTOM_FPS = 60;

/** Audio frames from the engine are only shown as fresh for a short window. */
export const VOICE_AUDIO_TTL_MS = 450;
export const BAND_COUNT = 24;

const clamp01 = (value) => {
  const n = Number(value);
  if (!Number.isFinite(n)) return 0;
  return Math.min(1, Math.max(0, n));
};

export function isVoiceState(value) {
  return typeof value === 'string' && VOICE_STATES.includes(value);
}

export function normalizeVoiceState(value) {
  const state = String(value || '').toLowerCase();
  return VOICE_STATES.includes(state) ? state : 'idle';
}

export function isRenderProfile(value) {
  return typeof value === 'string' && RENDER_PROFILE_KEYS.includes(value);
}

export function normalizeRenderProfile(value) {
  const profile = String(value || '').toLowerCase();
  return RENDER_PROFILE_KEYS.includes(profile) ? profile : DEFAULT_RENDER_PROFILE;
}

/** Honest, explicit label for a real engine audio frame. Never calls mock audio live. */
export function voiceSourceLabel(frame) {
  if (!frame || typeof frame !== 'object') return 'Voice Engine · kein Audiosignal';
  const source = String(frame.source || 'unbekannt');
  const live = frame.live === true;
  const mock = frame.mock === true;
  switch (source) {
    case 'microphone':
      return live ? 'Voice Engine · Mikrofon (LIVE)' : 'Voice Engine · Mikrofon (nicht live)';
    case 'wav-file':
      return 'Voice Engine · WAV-Datei (nicht live)';
    case 'synthetic':
      return 'Voice Engine · Testsignal (synthetisch, kein Mikrofon)';
    case 'manual':
      return 'Voice Engine · manuell eingespeist (Test, nicht live)';
    case 'tts-output':
      if (mock && live) return 'Voice Engine · MOCK-TTS (Testsignal, LIVE über Lautsprecher)';
      if (mock) return 'Voice Engine · MOCK-TTS (synthetisch, nicht live)';
      if (live) return 'Voice Engine · TTS (LIVE)';
      return 'Voice Engine · TTS (Engine-Ausgabe, nicht live)';
    default:
      return `Voice Engine · ${source}${mock ? ' (MOCK)' : ''}${live ? ' (LIVE)' : ''}`;
  }
}

export function engineAudioToVisual(frame) {
  const rawBands = Array.isArray(frame?.bands) ? frame.bands : [];
  const bands = new Array(BAND_COUNT).fill(0).map((_, i) => clamp01(rawBands[i] ?? 0));
  return {
    level: clamp01(frame?.level),
    bass: clamp01(frame?.bass),
    mid: clamp01(frame?.mid),
    treble: clamp01(frame?.treble),
    bands,
    bars: bands,
    source: String(frame?.source || 'unbekannt'),
    provider: String(frame?.provider || ''),
    live: frame?.live === true,
    mock: frame?.mock === true,
    speech: frame?.speech === true,
    engineAudio: true,
    fresh: true,
    label: voiceSourceLabel(frame),
  };
}

/** Neutral voice frame used between real audio frames. Never synthesizes audio. */
export function neutralVoiceAudio() {
  const zeros = new Array(BAND_COUNT).fill(0);
  return {
    level: 0,
    bass: 0,
    mid: 0,
    treble: 0,
    bands: zeros,
    bars: zeros.slice(),
    source: 'voice-none',
    provider: '',
    live: false,
    mock: false,
    speech: false,
    engineAudio: true,
    fresh: false,
    label: 'Voice Engine · kein Audiosignal',
  };
}

/**
 * Picks the audio source for the renderer.
 * - Voice Engine connected: only fresh real engine frames or neutral zero data.
 *   The browser demo signal is never used while the engine is connected.
 * - Voice Engine disconnected: falls back to the existing browser audio engine.
 */
export function selectVisualAudio({ voiceConnected, frame, frameAgeMs, browserSample = null }) {
  if (!voiceConnected) return browserSample;
  const fresh = frame && Number.isFinite(frameAgeMs) && frameAgeMs >= 0 && frameAgeMs <= VOICE_AUDIO_TTL_MS;
  if (fresh) {
    const visual = engineAudioToVisual(frame);
    visual.fresh = true;
    return visual;
  }
  return neutralVoiceAudio();
}

/**
 * Radial deformation profile (0..1) around the lattice ring from the 24 real
 * log-spaced frequency bands. The renderer uses it as subtle organic ring
 * displacement, not as a bar equalizer.
 */
export function radialDeformation(bands, points = 128) {
  if (!Array.isArray(bands) || bands.length === 0) return null;
  const count = Math.max(8, Math.floor(points));
  const n = bands.length;
  const values = bands.map((v) => clamp01(v));
  const out = new Array(count);
  for (let i = 0; i < count; i += 1) {
    const pos = (i / count) * n;
    const i0 = Math.floor(pos) % n;
    const i1 = (i0 + 1) % n;
    const frac = pos - Math.floor(pos);
    const smooth = frac * frac * (3 - 2 * frac);
    out[i] = values[i0] * (1 - smooth) + values[i1] * smooth;
  }
  return out;
}

export function bandAverage(bands) {
  if (!Array.isArray(bands) || !bands.length) return 0;
  let sum = 0;
  for (const value of bands) sum += clamp01(value);
  return sum / bands.length;
}

/**
 * Visual energy per Voice Engine state. When real engine audio is present,
 * LISTENING and SPEAKING follow the measured level instead of a synthetic
 * breathing floor. OFFLINE/GAMING/MUTED stay deliberately quiet.
 */
export function computeLatticeEnergy(state, t, audio) {
  const a = clamp01(audio?.level);
  const engine = audio?.engineAudio === true;
  switch (state) {
    case 'listening':
      return engine ? clamp01(a * 1.15) : clamp01(Math.max(a, 0.42 + 0.16 * Math.sin(t * 3.2)));
    case 'speaking':
      return engine ? clamp01(a * 1.2) : clamp01(Math.max(a, 0.46 + 0.2 * Math.sin(t * 6.2) * Math.sin(t * 2.3)));
    case 'thinking':
      return clamp01((engine ? 0.62 : 0.72) + 0.14 * Math.sin(t * 5.4) + (engine ? a * 0.2 : 0));
    case 'follow_up':
      return engine ? clamp01(0.14 + 0.04 * Math.sin(t * 2.2) + a * 0.9) : clamp01(0.2 + 0.06 * Math.sin(t * 2.2));
    case 'interrupted':
      return clamp01(0.86 + 0.1 * Math.sin(t * 16));
    case 'muted':
      return clamp01(0.03 + 0.01 * Math.sin(t * 0.7));
    case 'offline':
      return clamp01(0.04 + 0.015 * Math.sin(t * 0.6));
    case 'gaming':
      return clamp01(0.06 + 0.02 * Math.sin(t * 0.9));
    case 'tool':
      return clamp01(0.62 + 0.1 * Math.sin(t * 7));
    case 'approval':
      return clamp01(0.28 + 0.12 * Math.sin(t * 1.9));
    case 'success':
      return 0.45;
    case 'error':
      return 0.5;
    default:
      return clamp01(0.08 + 0.03 * Math.sin(t * 1.2) + a * 0.4);
  }
}

export const ACTIVE_LATTICE_STATES = [
  'listening',
  'thinking',
  'speaking',
  'follow_up',
  'interrupted',
  'tool',
  'approval',
  'success',
  'error',
];

/**
 * Render profile plan (V03). Focus is deliberately NOT an input: a visible
 * window must never slow down just because it lost keyboard focus. Only
 * hidden/minimized/fully occluded (`hidden`) or an invisible active canvas
 * (`visible: false`) pause rendering.
 *
 * - performance: 60 FPS whenever visible, independent of state and focus
 * - balanced: adaptive 30–60 FPS (active 60, idle 30)
 * - eco: 15 FPS with reduced effects
 * - gaming: configurable 15–30 FPS or paused (gamingFps <= 0)
 * - custom: user-defined FPS limit (5..144)
 * - prefers-reduced-motion caps the target at 20 FPS
 */
export function latticePlan(state, {
  profile = DEFAULT_RENDER_PROFILE,
  gamingFps = DEFAULT_GAMING_FPS,
  customFps = DEFAULT_CUSTOM_FPS,
  hidden = false,
  visible = true,
  reduceMotion = false,
  hasFreshAudio = false,
} = {}) {
  const key = normalizeRenderProfile(profile);
  if (hidden || !visible) {
    return { profile: key, mode: 'hidden', target: 0, lowDetail: true, pause: true };
  }
  if (key === 'gaming') {
    const fps = Number(gamingFps);
    if (!Number.isFinite(fps) || fps <= 0) {
      return { profile: key, mode: 'gaming-paused', target: 0, lowDetail: true, pause: true };
    }
    const target = Math.round(Math.min(30, Math.max(15, fps)));
    return { profile: key, mode: 'gaming', target, lowDetail: true, pause: false };
  }
  if (key === 'eco') {
    return {
      profile: key,
      mode: reduceMotion ? 'reduced' : 'eco',
      target: reduceMotion ? 8 : 15,
      lowDetail: true,
      pause: false,
    };
  }
  if (key === 'custom') {
    const fps = Number(customFps);
    const wanted = Number.isFinite(fps) ? Math.round(Math.min(144, Math.max(5, fps))) : DEFAULT_CUSTOM_FPS;
    const target = reduceMotion ? Math.min(wanted, 20) : wanted;
    return {
      profile: key,
      mode: reduceMotion ? 'reduced' : 'custom',
      target,
      lowDetail: target < 30 || reduceMotion,
      pause: false,
    };
  }
  if (key === 'balanced') {
    if (reduceMotion) {
      return { profile: key, mode: 'reduced', target: 20, lowDetail: true, pause: false };
    }
    const active = ACTIVE_LATTICE_STATES.includes(state) || hasFreshAudio;
    return {
      profile: key,
      mode: active ? 'active' : 'idle',
      target: active ? 60 : 30,
      lowDetail: false,
      pause: false,
    };
  }
  // performance (default)
  return {
    profile: key,
    mode: reduceMotion ? 'reduced' : 'performance',
    target: reduceMotion ? 20 : 60,
    lowDetail: reduceMotion,
    pause: false,
  };
}

/** True when the audio frame is fresh enough to drive the renderer. */
export function isFreshAudio(frame, now, ttlMs = VOICE_AUDIO_TTL_MS) {
  if (!frame || !Number.isFinite(now) || !Number.isFinite(frame.receivedAt)) return false;
  return now - frame.receivedAt >= 0 && now - frame.receivedAt <= ttlMs;
}
