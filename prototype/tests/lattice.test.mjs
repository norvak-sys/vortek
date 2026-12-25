import test from 'node:test';
import assert from 'node:assert/strict';
import {
  VOICE_STATES,
  VOICE_STATE_META,
  RENDER_PROFILES,
  RENDER_PROFILE_KEYS,
  DEFAULT_RENDER_PROFILE,
  GAMING_FPS_OPTIONS,
  VOICE_AUDIO_TTL_MS,
  normalizeVoiceState,
  normalizeRenderProfile,
  voiceSourceLabel,
  engineAudioToVisual,
  neutralVoiceAudio,
  selectVisualAudio,
  radialDeformation,
  computeLatticeEnergy,
  latticePlan,
  isFreshAudio,
} from '../js/lattice.js';

const bands = new Array(24).fill(0.05);
bands[6] = 0.95;
bands[14] = 0.6;

const baseFrame = {
  source: 'tts-output',
  live: true,
  mock: false,
  provider: 'piper-tts',
  level: 0.62,
  bass: 0.4,
  mid: 0.7,
  treble: 0.3,
  bands,
  speech: true,
};

test('alle neun Voice-Engine-Zustände sind definiert und normalisiert', () => {
  assert.deepEqual(VOICE_STATES, [
    'idle', 'listening', 'thinking', 'speaking', 'follow_up',
    'interrupted', 'muted', 'offline', 'gaming',
  ]);
  for (const state of VOICE_STATES) {
    assert.equal(normalizeVoiceState(state), state);
    assert.ok(VOICE_STATE_META[state].label);
    assert.equal(VOICE_STATE_META[state].code, state.toUpperCase());
  }
  assert.equal(normalizeVoiceState('unbekannt'), 'idle');
  assert.equal(normalizeVoiceState(null), 'idle');
  assert.equal(normalizeVoiceState('INTERRUPTED'), 'interrupted');
  assert.equal(normalizeVoiceState('FOLLOW_UP'), 'follow_up');
});

test('Audioquellen-Labels unterscheiden LIVE, nicht live, synthetisch und MOCK', () => {
  assert.equal(voiceSourceLabel({ source: 'microphone', live: true, mock: false }), 'Voice Engine · Mikrofon (LIVE)');
  assert.equal(voiceSourceLabel({ source: 'wav-file', live: false, mock: false }), 'Voice Engine · WAV-Datei (nicht live)');
  assert.equal(voiceSourceLabel({ source: 'synthetic', live: false, mock: false }), 'Voice Engine · Testsignal (synthetisch, kein Mikrofon)');
  const mockTtsLive = voiceSourceLabel({ source: 'tts-output', live: true, mock: true });
  assert.match(mockTtsLive, /MOCK-TTS/);
  assert.match(mockTtsLive, /LIVE/);
  const mockTtsFile = voiceSourceLabel({ source: 'tts-output', live: false, mock: true });
  assert.match(mockTtsFile, /MOCK-TTS/);
  assert.match(mockTtsFile, /nicht live/);
  assert.equal(voiceSourceLabel({ source: 'tts-output', live: true, mock: false }), 'Voice Engine · TTS (LIVE)');
  assert.equal(voiceSourceLabel({ source: 'tts-output', live: false, mock: false }), 'Voice Engine · TTS (Engine-Ausgabe, nicht live)');
  assert.equal(voiceSourceLabel(null), 'Voice Engine · kein Audiosignal');
  for (const frame of [
    { source: 'tts-output', live: false, mock: true },
    { source: 'synthetic', live: false, mock: false },
    { source: 'wav-file', live: false, mock: false },
  ]) {
    const label = voiceSourceLabel(frame);
    assert.ok(!/(?<!MOCK-TTS \()LIVE/.test(label), `nicht-live-Frame darf nicht als LIVE erscheinen: ${label}`);
  }
});

test('radiale Band-Deformation bildet echte Frequenzbänder organisch ab', () => {
  assert.equal(radialDeformation([], 64), null);
  assert.equal(radialDeformation(null, 64), null);
  const flat = radialDeformation(new Array(24).fill(0), 128);
  assert.equal(flat.length, 128);
  assert.ok(flat.every((v) => v === 0));
  const radial = radialDeformation(bands, 128);
  assert.equal(radial.length, 128);
  const peakIndex = radial.indexOf(Math.max(...radial));
  assert.ok(peakIndex >= 30 && peakIndex <= 36, `Bandenpeak muss bei Band 6 liegen, war ${peakIndex}`);
  assert.ok(radial.every((v) => v >= 0 && v <= 1));
  let maxJump = 0;
  for (let i = 0; i < radial.length; i += 1) {
    maxJump = Math.max(maxJump, Math.abs(radial[(i + 1) % radial.length] - radial[i]));
  }
  assert.ok(maxJump < 0.35, `zu sprunghafte Deformation: ${maxJump}`);
});

test('selectVisualAudio nutzt bei verbundener Engine nur echte frische Frames', () => {
  const browserSample = { source: 'demo', level: 0.9, bars: new Array(24).fill(0.8) };
  assert.equal(selectVisualAudio({ voiceConnected: false, frame: baseFrame, frameAgeMs: 10, browserSample }), browserSample);

  const fresh = selectVisualAudio({ voiceConnected: true, frame: baseFrame, frameAgeMs: 20, browserSample });
  assert.equal(fresh.engineAudio, true);
  assert.equal(fresh.fresh, true);
  assert.equal(fresh.level, 0.62);
  assert.equal(fresh.bands.length, 24);
  assert.equal(fresh.bands[6], 0.95);
  assert.equal(fresh.live, true);
  assert.equal(fresh.mock, false);
  assert.equal(fresh.label, 'Voice Engine · TTS (LIVE)');

  const stale = selectVisualAudio({
    voiceConnected: true,
    frame: { ...baseFrame, receivedAt: 1000 },
    frameAgeMs: VOICE_AUDIO_TTL_MS + 1,
    browserSample,
  });
  assert.equal(stale.engineAudio, true);
  assert.equal(stale.fresh, false);
  assert.equal(stale.level, 0);
  assert.ok(stale.bands.every((v) => v === 0));
  assert.equal(stale.source, 'voice-none');
  assert.equal(stale.label, 'Voice Engine · kein Audiosignal');
  assert.notEqual(stale, browserSample);

  const none = selectVisualAudio({ voiceConnected: true, frame: null, frameAgeMs: null, browserSample });
  assert.equal(none.label, 'Voice Engine · kein Audiosignal');
  assert.equal(none.level, 0);
});

test('Mock-Audio wird als Mock gekennzeichnet und nie als echtes Live-Audio ausgegeben', () => {
  const mockFrame = { ...baseFrame, source: 'tts-output', mock: true, live: false, provider: 'mock-tts' };
  const visual = engineAudioToVisual(mockFrame);
  assert.equal(visual.mock, true);
  assert.equal(visual.live, false);
  assert.match(visual.label, /MOCK-TTS/);
  assert.match(visual.label, /nicht live/);
  const synth = engineAudioToVisual({ ...baseFrame, source: 'synthetic', live: false, mock: false });
  assert.match(synth.label, /Testsignal \(synthetisch/);
  assert.equal(synth.live, false);
  assert.equal(neutralVoiceAudio().mock, false);
  assert.equal(neutralVoiceAudio().live, false);
});

test('Energie folgt bei LISTENING/SPEAKING echten Pegeln statt fester Grundwelle', () => {
  const engineSilence = { engineAudio: true, level: 0 };
  const engineLoud = { engineAudio: true, level: 0.8 };
  assert.equal(computeLatticeEnergy('listening', 0.5, engineSilence), 0);
  assert.ok(computeLatticeEnergy('listening', 0.5, engineLoud) > 0.8);
  assert.equal(computeLatticeEnergy('speaking', 0.5, engineSilence), 0);
  assert.ok(computeLatticeEnergy('speaking', 0.5, engineLoud) > 0.9);
  assert.ok(computeLatticeEnergy('listening', 0.5, { level: 0, source: 'idle' }) > 0.35);
  assert.ok(computeLatticeEnergy('offline', 0, {}) < 0.08);
  assert.ok(computeLatticeEnergy('gaming', 0, {}) < 0.1);
  assert.ok(computeLatticeEnergy('muted', 0, {}) < 0.06);
  assert.ok(computeLatticeEnergy('interrupted', 0, {}) > 0.75);
  assert.ok(computeLatticeEnergy('idle', 0, { level: 0 }) < 0.15);
  // FOLLOW-UP stays calm but reacts to a fresh real level.
  assert.ok(computeLatticeEnergy('follow_up', 0, engineSilence) < 0.25);
  assert.ok(computeLatticeEnergy('follow_up', 0, engineLoud) > 0.8);
});

test('PERFORMANCE liefert 60 FPS bei sichtbarem Fenster – Fokus ist kein Eingang', () => {
  assert.equal(DEFAULT_RENDER_PROFILE, 'performance');
  assert.deepEqual(RENDER_PROFILE_KEYS, ['performance', 'balanced', 'eco', 'gaming', 'custom']);
  assert.ok(RENDER_PROFILES.performance.label);
  for (const state of ['idle', 'listening', 'thinking', 'speaking', 'follow_up', 'interrupted', 'muted', 'offline', 'gaming']) {
    const plan = latticePlan(state, { profile: 'performance' });
    assert.equal(plan.target, 60, `Zustand ${state} muss im Profil performance 60 FPS liefern`);
    assert.equal(plan.mode, 'performance');
    assert.equal(plan.lowDetail, false);
    assert.equal(plan.pause, false);
  }
  // Explicitly passing focus flags must not change anything (they are ignored).
  const focused = latticePlan('idle', { profile: 'performance', hasFocus: true });
  const blurred = latticePlan('idle', { profile: 'performance', hasFocus: false, focused: false });
  assert.equal(focused.target, blurred.target);
  assert.equal(blurred.target, 60);
});

test('BALANCED ist adaptiv 30–60 FPS, ECO 15 FPS reduziert', () => {
  assert.equal(latticePlan('idle', { profile: 'balanced' }).target, 30);
  assert.equal(latticePlan('listening', { profile: 'balanced' }).target, 60);
  assert.equal(latticePlan('speaking', { profile: 'balanced' }).target, 60);
  assert.equal(latticePlan('follow_up', { profile: 'balanced' }).target, 60);
  assert.equal(latticePlan('thinking', { profile: 'balanced', hasFreshAudio: true }).target, 60);
  assert.equal(latticePlan('idle', { profile: 'balanced', reduceMotion: true }).target, 20);

  const eco = latticePlan('speaking', { profile: 'eco' });
  assert.equal(eco.target, 15);
  assert.equal(eco.mode, 'eco');
  assert.equal(eco.lowDetail, true);
  assert.equal(latticePlan('idle', { profile: 'eco' }).target, 15);
  assert.equal(latticePlan('idle', { profile: 'eco', reduceMotion: true }).target, 8);
});

test('GAMING ist 15–30 FPS oder pausiert; CUSTOM nutzt eigene Grenze', () => {
  assert.deepEqual(GAMING_FPS_OPTIONS, [15, 24, 30, 0]);
  assert.equal(latticePlan('idle', { profile: 'gaming', gamingFps: 15 }).target, 15);
  assert.equal(latticePlan('speaking', { profile: 'gaming', gamingFps: 24 }).target, 24);
  assert.equal(latticePlan('idle', { profile: 'gaming', gamingFps: 30 }).target, 30);
  assert.equal(latticePlan('idle', { profile: 'gaming', gamingFps: 60 }).target, 30);
  assert.equal(latticePlan('idle', { profile: 'gaming', gamingFps: 5 }).target, 15);
  const paused = latticePlan('speaking', { profile: 'gaming', gamingFps: 0 });
  assert.equal(paused.target, 0);
  assert.equal(paused.pause, true);
  assert.equal(paused.mode, 'gaming-paused');

  assert.equal(latticePlan('idle', { profile: 'custom', customFps: 45 }).target, 45);
  assert.equal(latticePlan('idle', { profile: 'custom', customFps: 45 }).lowDetail, false);
  assert.equal(latticePlan('idle', { profile: 'custom', customFps: 20 }).lowDetail, true);
  assert.equal(latticePlan('idle', { profile: 'custom', customFps: 500 }).target, 144);
  assert.equal(latticePlan('idle', { profile: 'custom', customFps: 1 }).target, 5);
  assert.equal(latticePlan('idle', { profile: 'custom', customFps: 45, reduceMotion: true }).target, 20);
});

test('unsichtbare Darstellung pausiert unabhängig vom Profil (verdeckt/minimiert)', () => {
  for (const profile of RENDER_PROFILE_KEYS) {
    const hidden = latticePlan('speaking', { profile, hidden: true, hasFreshAudio: true });
    assert.equal(hidden.target, 0, `${profile} muss bei verdecktem Tab pausieren`);
    assert.equal(hidden.pause, true);
    assert.equal(hidden.mode, 'hidden');
    const notVisible = latticePlan('listening', { profile, visible: false, hasFreshAudio: true });
    assert.equal(notVisible.target, 0, `${profile} muss bei unsichtbarem Canvas pausieren`);
    assert.equal(notVisible.pause, true);
  }
  // Partial visibility (visible: true) keeps running.
  assert.equal(latticePlan('idle', { profile: 'performance', visible: true, hidden: false }).target, 60);
});

test('normalizeRenderProfile fällt sicher auf performance zurück', () => {
  assert.equal(normalizeRenderProfile('ECO'), 'eco');
  assert.equal(normalizeRenderProfile('gaming'), 'gaming');
  assert.equal(normalizeRenderProfile('quatsch'), 'performance');
  assert.equal(normalizeRenderProfile(null), 'performance');
});

test('isFreshAudio prüft das Zeitfenster strikt', () => {
  const frame = { receivedAt: 1000 };
  assert.equal(isFreshAudio(frame, 1200), true);
  assert.equal(isFreshAudio(frame, 1000 + VOICE_AUDIO_TTL_MS + 1), false);
  assert.equal(isFreshAudio(frame, 900), false);
  assert.equal(isFreshAudio(null, 1000), false);
});
