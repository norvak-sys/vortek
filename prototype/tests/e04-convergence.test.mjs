import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { ASSISTANT_STATES } from '../js/contract.js';
import {
  VOICE_STATES,
  VOICE_STATE_META,
  normalizeVoiceState,
  normalizeRenderProfile,
  latticePlan,
  RENDER_PROFILE_KEYS,
} from '../js/lattice.js';
import { createSseParser, voiceEventToState } from '../js/voice-bridge.js';

const appSrc = readFileSync(new URL('../js/app.js', import.meta.url), 'utf8');
const indexSrc = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
const stylesSrc = readFileSync(new URL('../styles.css', import.meta.url), 'utf8');

test('E04: alle geforderten visuellen Zustände sind definiert und beschriftet', () => {
  const required = {
    idle: 'Bereit',
    listening: 'Hört zu',
    thinking: 'Denkt nach',
    speaking: 'Spricht',
    interrupted: 'Unterbrochen',
    error: 'Fehler',
    gaming: 'Gaming',
  };
  for (const [state, label] of Object.entries(required)) {
    assert.ok(ASSISTANT_STATES[state], `ASSISTANT_STATES fehlt ${state}`);
    assert.equal(ASSISTANT_STATES[state].label, label, `Label für ${state}`);
    assert.match(stylesSrc, new RegExp(`html\\[data-state="${state}"\\]`), `CSS-Zustand ${state}`);
  }
  // Voice Engine state set (V03) plus shared labels.
  for (const state of ['idle', 'listening', 'thinking', 'speaking', 'follow_up', 'interrupted', 'muted', 'offline', 'gaming']) {
    assert.ok(VOICE_STATES.includes(state), `VOICE_STATES fehlt ${state}`);
    assert.equal(normalizeVoiceState(state), state);
    assert.ok(VOICE_STATE_META[state]?.code, `VOICE_STATE_META fehlt ${state}`);
  }
  assert.equal(ASSISTANT_STATES.follow_up.label, 'Folgefrage möglich');
  assert.equal(normalizeVoiceState('gaming'), 'gaming');
  assert.equal(normalizeVoiceState('unbekannt'), 'idle');
  // The UI writes the visible state to <html data-state> and uses voice state while connected.
  assert.match(appSrc, /document\.documentElement\.dataset\.state = name/);
  assert.match(appSrc, /function displayStateName\(\) \{\s*if \(!state\.voiceConnected\) return state\.name;\s*const engineState = normalizeVoiceState\(state\.voiceEngineState\);/);
});

test('E04: Unterbrechung bleibt als visueller Zustand sichtbar und wird nicht vom Folgezustand verschluckt', () => {
  assert.match(appSrc, /const INTERRUPTED_VISUAL_HOLD_MS = 500;/);
  assert.match(appSrc, /function noteVoiceEngineStateForVisuals\(engineState\)/);
  assert.match(appSrc, /engineState === 'interrupted'\) return 'interrupted'/);
  assert.match(appSrc, /engineState === 'listening' && voiceInterruptedUntil > visualNowMs\(\)\) return 'interrupted'/);
  assert.match(appSrc, /noteVoiceEngineStateForVisuals\(state\.voiceEngineState\)/);
  assert.match(appSrc, /clearInterruptedVisualHold\(\)/);
  // Barge-in cancellation is mirrored in the chat, even when no TTS segment existed yet.
  assert.match(appSrc, /voice\.turn' && data\.phase === 'cancelled'/);
  assert.match(appSrc, /Antwort unterbrochen\./);
  assert.match(appSrc, /JARVIS · Sprache · unterbrochen/);
});

test('E04: E03A-Routing-Diagnose ist in die V03-Oberfläche integriert', () => {
  for (const id of ['diagnostics-dialog', 'diagnostics-open', 'jarvis-routing-meta', 'jarvis-routing-summary', 'jarvis-routing-list', 'gaming-toggle']) {
    assert.match(indexSrc, new RegExp(`id="${id}"`), `DOM-Element ${id}`);
  }
  assert.match(indexSrc, /Adaptives Routing &amp; GPU \(E05\)/);
  assert.match(indexSrc, /id="jarvis-model"/);
  assert.match(appSrc, /async function applyJarvisModel\(\)/);
  assert.match(appSrc, /async function loadJarvisRoutingDiagnostics\(\)/);
  assert.match(appSrc, /jarvisAdapter\.diagnostics\(\)/);
  assert.match(appSrc, /item\.pathLabel \|\| item\.path/);
  assert.match(appSrc, /item\.fallbackUsed \? ' \(Fallback\)'/);
  assert.match(appSrc, /hardware-row/);
  assert.match(appSrc, /jarvis-routing-list/);
  // Separate local and online path labels stay visible in chat metadata and diagnostics.
  assert.match(appSrc, /routing\.pathLabel \|\| source/);
  assert.match(appSrc, /getDiagnostics: \(\) =>/);
  assert.match(appSrc, /jarvisRouting: state\.jarvisRoutingDiagnostics/);
  // The legacy online path is not part of this build: the client never opts in.
  assert.doesNotMatch(appSrc, /external\s*=\s*(true|window\.confirm)/);
  // Gaming mode follows the actual JARVIS mode and stays available in the diagnostics dialog.
  assert.match(appSrc, /state\.jarvisStatus\?\.fields\?\.mode === 'GAMING'/);
  assert.match(appSrc, /setGamingMode: \(on\) =>/);
});

test('E04: getrennte Bildschirm- und Sprachantworten überstehen die Voice-Bridge', () => {
  const parser = createSseParser();
  const stream = [
    'event: voice.stt',
    'data: {"proto":"ferrum.voice.v1","type":"voice.stt","seq":1,"data":{"phase":"final","turnId":"v1","text":"Woran arbeiten wir momentan?"}}',
    '',
    'event: voice.brain',
    'data: {"proto":"ferrum.voice.v1","type":"voice.brain","seq":2,"data":{"phase":"done","turnId":"v1","meta":{"displayText":"Wir arbeiten an FERRUM Evolution in Phase E04. Lokaler Git-Stand abc1234.","speech":"Wir arbeiten an FERRUM Evolution in Phase E04."}}}',
    '',
    'event: voice.tts',
    'data: {"proto":"ferrum.voice.v1","type":"voice.tts","seq":3,"data":{"phase":"segment","turnId":"v1","text":"Wir arbeiten an FERRUM Evolution in Phase E04."}}',
    '',
    'event: voice.turn',
    'data: {"proto":"ferrum.voice.v1","type":"voice.turn","seq":4,"data":{"phase":"cancelled","turnId":"v2","reason":"barge_in"}}',
    '',
  ].join('\n') + '\n';
  const events = parser.push(stream);
  assert.equal(events.length, 4);
  assert.equal(events[1].type, 'voice.brain');
  assert.match(events[1].data.meta.displayText, /Lokaler Git-Stand/);
  assert.doesNotMatch(events[1].data.meta.speech, /Lokaler Git-Stand/);
  assert.notEqual(events[1].data.meta.displayText, events[1].data.meta.speech);
  assert.equal(events[2].type, 'voice.tts');
  assert.equal(events[2].data.phase, 'segment');
  assert.equal(events[3].type, 'voice.turn');
  assert.equal(events[3].data.phase, 'cancelled');
  // UI consumes displayText for the visible message and speech/TTS text for the spoken channel.
  assert.match(appSrc, /data\.meta\?\.displayText/);
  assert.match(appSrc, /voiceTurnView\.msg\.text = display/);
  assert.match(appSrc, /voiceTurnView\.msg\.text = voiceTurnView\.display \|\| voiceTurnView\.text/);
  // State helper still accepts interrupted/gaming voice states from the engine.
  const base = { state: 'thinking', mode: 'normal', turn_id: 'v1' };
  assert.equal(voiceEventToState(base, { type: 'voice.state', data: { state: 'interrupted' } }).state, 'interrupted');
  assert.equal(voiceEventToState(base, { type: 'voice.state', data: { state: 'gaming' } }).state, 'gaming');
});

test('E04: Renderer-Profile (Gaming/Performance) und Gaming-Zustand bleiben erhalten', () => {
  assert.deepEqual(RENDER_PROFILE_KEYS, ['performance', 'balanced', 'eco', 'gaming', 'custom']);
  assert.equal(normalizeRenderProfile('gaming'), 'gaming');
  assert.equal(normalizeRenderProfile('unbekannt'), 'performance');
  assert.equal(latticePlan('idle', { profile: 'performance' }).target, 60);
  assert.equal(latticePlan('gaming', { profile: 'performance', hasFocus: false }).target, 60);
  assert.equal(latticePlan('idle', { profile: 'gaming', gamingFps: 24 }).target, 24);
  assert.equal(latticePlan('speaking', { profile: 'gaming', gamingFps: 0 }).pause, true);
  assert.equal(latticePlan('idle', { profile: 'eco' }).target, 15);
  assert.match(appSrc, /function syncGamingMode\(\)/);
  assert.match(appSrc, /function setRenderProfile\(profile\)/);
  assert.match(appSrc, /setRenderProfileOptions: \(opts\) =>/);
  assert.match(appSrc, /setRenderProfile: \(profile\) =>/);
});

test('E04: gemeinsamer Windows-Starter führt Gateway, JARVIS und Voice Engine zusammen', () => {
  const starter = readFileSync(new URL('../../scripts/start-ferrum.ps1', import.meta.url), 'utf8');
  assert.match(starter, /#requires -Version 7\.0/);
  assert.match(starter, /ValidateRange\(1024, 65535\)\]\[int\]\$GatewayPort = 18787/);
  assert.match(starter, /ValidateRange\(1024, 65535\)\]\[int\]\$VoicePort = 8788/);
  assert.match(starter, /\[string\]\$InputDevice/);
  assert.match(starter, /\[string\]\$OutputDevice/);
  assert.match(starter, /\[switch\]\$Stop/);
  assert.doesNotMatch(starter, /AllowFcc|FccRoot/);
  assert.match(starter, /FERRUM_JARVIS_BIN/);
  assert.match(starter, /FERRUM_GATEWAY_TOKEN/);
  assert.match(starter, /Port \$GatewayPort ist belegt/);
  assert.match(starter, /Port \$VoicePort ist belegt/);
  assert.match(starter, /e05-session\.json/);
  assert.match(starter, /e05-voice\.out\.log/);
  assert.match(starter, /e05-gateway\.out\.log/);
  assert.match(starter, /FERRUM_BRAIN_LAB = '5'/);
  assert.match(starter, /FERRUM_GPU_MODEL/);
  assert.match(starter, /\$url = "\$Origin\/"/);
  assert.doesNotMatch(starter, /#\$entry/);
  assert.match(starter, /Get-PortOwner/);
});

test('HF01: eingebettete UI nutzt Runtime-Konfiguration ohne Entry-Hash', async () => {
  const { loadGatewayConfig } = await import('../js/gateway.js');
  const keys = ['window', 'location', 'sessionStorage', 'history'];
  const prev = Object.fromEntries(keys.map((key) => [key, globalThis[key]]));
  let replaced = 0;
  globalThis.window = {
    __FERRUM_EMBEDDED__: true,
    __FERRUM_CONFIG__: {
      gatewayUrl: 'http://127.0.0.1:18787',
      token: 'test-gateway-token-placeholder',
      model: 'ferrum-mock-1',
      configPath: 'Lokale Sitzung',
      brain: true,
      voiceUrl: 'http://127.0.0.1:8788',
      voiceToken: 'test-voice-token-placeholder',
    },
  };
  globalThis.location = { hash: '', pathname: '/', origin: 'http://127.0.0.1:18787' };
  globalThis.sessionStorage = { getItem: () => null, setItem: () => {} };
  globalThis.history = { replaceState: () => { replaced += 1; } };
  try {
    const cfg = await loadGatewayConfig();
    assert.equal(cfg.gatewayUrl, 'http://127.0.0.1:18787');
    assert.equal(cfg.token, 'test-gateway-token-placeholder');
    assert.equal(cfg.voiceUrl, 'http://127.0.0.1:8788');
    assert.equal(cfg.voiceToken, 'test-voice-token-placeholder');
    assert.equal(cfg.brain, true);
    assert.equal(replaced, 0);
    globalThis.window = { __FERRUM_EMBEDDED__: true };
    await assert.rejects(() => loadGatewayConfig(), /Bitte über Start-Brain öffnen/);
  } finally {
    for (const key of keys) {
      if (prev[key] === undefined) delete globalThis[key];
      else globalThis[key] = prev[key];
    }
  }
});
