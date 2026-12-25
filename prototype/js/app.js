// FERRUM U04 demo · application glue
// Local gateway client, deterministic demo brain, signed synthetic telemetry.

import { SyntheticCoreBus, EnvelopeVerifier } from './telemetry.js';
import { createAudioEngine } from './audio.js';
import { createVisuals, NEURAL_CAPTIONS } from './visuals.js';
import { createDemoBrain } from './brain.js';
import { loadGatewayConfig, createGatewayClient } from './gateway.js';
import { ASSISTANT_STATES, CONNECTION_LABELS, CONTRACT_RELEASE, PROTO, JARVIS_PROTOCOL, makeTurnId, validateEnvelope, validateTelemetrySnapshot } from './contract.js';
import { createDemoAdapter, createGatewayChatAdapter, createJarvisAdapter, createBrainRouter } from './brain-adapters.js';
import { createVoiceLayer } from './voice.js';
import { createVoiceBridge } from './voice-bridge.js';
import {
  VOICE_STATE_META,
  normalizeVoiceState,
  selectVisualAudio,
  RENDER_PROFILES,
  normalizeRenderProfile,
  DEFAULT_RENDER_PROFILE,
  DEFAULT_GAMING_FPS,
  DEFAULT_CUSTOM_FPS,
} from './lattice.js';

const $ = (sel, root = document) => root.querySelector(sel);
const $$ = (sel, root = document) => [...root.querySelectorAll(sel)];
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));
const fmtInt = (v) => Math.round(Number(v)).toLocaleString('de-DE');
const fmt1 = (v) => Number(v).toLocaleString('de-DE', { minimumFractionDigits: 1, maximumFractionDigits: 1 });

const STATES = ASSISTANT_STATES;
const CONCEPTS = ['industrial', 'neural', 'command'];
const KIND_LABELS = { tick: 'Demo-Takt', tamper: 'Test: Manipulation', replay: 'Test: Replay', stale: 'Test: Abgelaufen' };

const GATEWAY_SYSTEM = 'Du bist FERRUM, ein transparenter lokaler Assistent in einem Offline-Demo-Prototyp. Antworte knapp und auf Deutsch. Du hast keine Werkzeuge und kannst keine Aktionen ausführen oder Systeme steuern; behaupte das auch nicht. Wenn du etwas nicht weißt, sage es.';
const DEMO_VERSION = 'U04-demo-1';

const els = {
  app: $('#app'),
  chat: $('#chat'),
  prompt: $('#prompt'),
  composer: $('#composer'),
  approval: $('#approval'),
  approvalText: $('#approval-text'),
  approveBtn: $('#approve-btn'),
  denyBtn: $('#deny-btn'),
  micBtn: $('#mic-btn'),
  ttsBtn: $('#tts-btn'),
  brainLabel: $('#brain-label'),
  clock: $('#clock'),
  toast: $('#toast'),
  verifyBadge: $('#verify-badge'),
  verifyResult: $('#verify-result'),
  tSeq: $('#t-seq'),
  tAge: $('#t-age'),
  tLatency: $('#t-latency'),
  keyFingerprint: $('#key-fingerprint'),
  telemetryLog: $('#telemetry-log'),
  btnTamper: $('#btn-tamper'),
  btnReplay: $('#btn-replay'),
  btnStale: $('#btn-stale'),
  audioBars: $('#audio-bars'),
  audioSourceLabel: $('#audio-source-label'),
  neuralCaption: $('#neural-caption'),
  cmdAudit: $('#cmd-audit'),
  gatewayStatus: $('#gateway-status'),
  gatewayStatusText: $('#gateway-status-text'),
  gatewayOpen: $('#gateway-open'),
  gatewayDialog: $('#gateway-dialog'),
  gatewayForm: $('#gateway-form'),
  gatewayClose: $('#gateway-close'),
  gatewayOk: $('#gateway-ok'),
  gatewayRecheck: $('#gateway-recheck'),
  gatewayDetail: $('#gateway-detail'),
  gatewayUrl: $('#gateway-url'),
  gatewayModel: $('#gateway-model'),
  gatewayConfigPath: $('#gateway-config-path'),
  selftestOpen: $('#selftest-open'),
  selftestDialog: $('#selftest-dialog'),
  selftestClose: $('#selftest-close'),
  selftestRun: $('#selftest-run'),
  selftestDownload: $('#selftest-download'),
  selftestSummary: $('#selftest-summary'),
  selftestResults: $('#selftest-results'),
  liveBadge: $('#live-badge'),
  liveBadgeText: $('#live-badge-text'),
  indSource: $('#ind-source'),
  indBus: $('#ind-bus'),
  subCoreDetail: $('#sub-core-detail'),
  subWallpaperDetail: $('#sub-wallpaper-detail'),
  subNexusDetail: $('#sub-nexus-detail'),
  airflowTag: $('#airflow-tag'),
  diagnosticsOpen: $('#diagnostics-open'),
  diagnosticsDialog: $('#diagnostics-dialog'),
  diagnosticsClose: $('#diagnostics-close'),
  diagnosticsRefresh: $('#diagnostics-refresh'),
  diagnosticsContract: $('#diagnostics-contract'),
  componentList: $('#component-list'),
  capabilitiesList: $('#capabilities-list'),
  capabilitiesSource: $('#capabilities-source'),
  brainSelect: $('#brain-select'),
  connRecheck: $('#conn-recheck'),
  connToggle: $('#conn-toggle'),
  connectionDetail: $('#connection-detail'),
  jarvisMode: $('#jarvis-mode'),
  jarvisModeApply: $('#jarvis-mode-apply'),
  jarvisModel: $('#jarvis-model'),
  jarvisModelApply: $('#jarvis-model-apply'),
  jarvisDetail: $('#jarvis-detail'),
  telemetrySourceDetail: $('#telemetry-source-detail'),
  rendererStats: $('#renderer-stats'),
  gamingToggle: $('#gaming-toggle'),
  voiceDetail: $('#voice-detail'),
  voiceEngine: $('#voice-engine'),
  voiceEngineState: $('#voice-engine-state'),
  voiceEngineSource: $('#voice-engine-source'),
  vePtt: $('#ve-ptt'),
  veInterrupt: $('#ve-interrupt'),
  veMode: $('#ve-mode'),
  veMute: $('#ve-mute'),
  veListen: $('#ve-listen'),
  veWake: $('#ve-wake'),
  renderProfile: $('#render-profile'),
  settingsOpen: $('#settings-open'),
  settingsDialog: $('#settings-dialog'),
  settingsForm: $('#settings-form'),
  settingsClose: $('#settings-close'),
  settingsCancel: $('#settings-cancel'),
  settingsStatus: $('#settings-status'),
  settingsHint: $('#vs-settings-hint'),
  vsInput: $('#vs-input'),
  vsOutput: $('#vs-output'),
  vsVoiceName: $('#vs-voice-name'),
  vsVoiceProfile: $('#vs-voice-profile'),
  vsVoicePerformance: $('#vs-voice-performance'),
  vsVoiceProfileDetail: $('#vs-voice-profile-detail'),
  vsTtsSpeed: $('#vs-tts-speed'),
  vsTtsSpeedValue: $('#vs-tts-speed-value'),
  vsVolume: $('#vs-volume'),
  vsVolumeValue: $('#vs-volume-value'),
  vsMuted: $('#vs-muted'),
  vsHandsFree: $('#vs-hands-free'),
  vsWakeWord: $('#vs-wake-word'),
  vsWakePhrases: $('#vs-wake-phrases'),
  vsWakeSensitivity: $('#vs-wake-sensitivity'),
  vsWakeSensitivityValue: $('#vs-wake-sensitivity-value'),
  vsWakeEngine: $('#vs-wake-engine'),
  vsFollowup: $('#vs-followup'),
  vsFollowupValue: $('#vs-followup-value'),
  vsVoiceIdEnabled: $('#vs-voiceid-enabled'),
  vsVoiceIdThreshold: $('#vs-voiceid-threshold'),
  vsVoiceIdThresholdValue: $('#vs-voiceid-threshold-value'),
  vsVoiceIdStatus: $('#vs-voiceid-status'),
  vsVoiceIdConsent: $('#vs-voiceid-consent'),
  vsVoiceIdEnroll: $('#vs-voiceid-enroll'),
  vsVoiceIdDelete: $('#vs-voiceid-delete'),
  vsProfile: $('#vs-profile'),
  vsGamingFpsRow: $('#vs-gaming-fps-row'),
  vsGamingFps: $('#vs-gaming-fps'),
  vsCustomFpsRow: $('#vs-custom-fps-row'),
  vsCustomFps: $('#vs-custom-fps'),
  vsCustomFpsValue: $('#vs-custom-fps-value'),
  vsRenderDetail: $('#vs-render-detail'),
  voiceEngineDetail: $('#voice-engine-detail'),
  voiceDeviceDetail: $('#voice-device-detail'),
  voiceDevicesRefresh: $('#voice-devices-refresh'),
  voiceReconnect: $('#voice-reconnect'),
  jarvisTelemetryMeta: $('#jarvis-telemetry-meta'),
  jarvisTelemetryRefresh: $('#jarvis-telemetry-refresh'),
  jarvisTelemetrySummary: $('#jarvis-telemetry-summary'),
  jarvisTelemetryList: $('#jarvis-telemetry-list'),
  jarvisRoutingMeta: $('#jarvis-routing-meta'),
  jarvisRoutingSummary: $('#jarvis-routing-summary'),
  jarvisRoutingList: $('#jarvis-routing-list'),
};

const state = {
  concept: 'industrial',
  name: 'idle',
  messages: [],
  pendingApproval: null,
  resolvingApproval: false,
  turnSeq: 0,
  lastPayload: null,
  lastVerification: null,
  lastValidEnvelope: null,
  gatewayHistory: [],
  gatewayStatus: 'connecting',
  gatewayDetail: 'Gateway wird geprüft.',
  gatewayConfig: null,
  gatewayClient: null,
  selftestReport: null,
  selftestRunning: false,
  ttsEnabled: false,
  listening: false,
  recognition: null,
  brainPreference: 'auto',
  brainRouter: null,
  demoAdapter: null,
  gatewayAdapter: null,
  jarvisAdapter: null,
  jarvisConnected: false,
  jarvisStatus: null,
  jarvisCapabilities: null,
  gatewayCapabilities: null,
  gatewayDiagnostics: null,
  gatewayManualPaused: false,
  gatewayFailures: 0,
  components: {},
  voiceLayer: null,
  voiceBridge: null,
  voiceConnected: false,
  voiceConnection: 'disconnected',
  voiceEngineState: 'idle',
  voiceEngineStatus: null,
  voiceLastError: null,
  voiceHealth: null,
  voiceDevices: null,
  voiceSettings: null,
  voiceId: null,
  voiceSettingsBusy: false,
  voiceLastErrorToastAt: -10000,
  renderPrefs: { profile: DEFAULT_RENDER_PROFILE, gamingFps: DEFAULT_GAMING_FPS, customFps: DEFAULT_CUSTOM_FPS },
  telemetryLive: null,
  liveTimeout: null,
  gamingMode: false,
  gamingManual: null,
  activeJarvisTurn: null,
  jarvisTelemetry: null,
  jarvisTelemetryError: null,
  jarvisTelemetryBusy: false,
  jarvisRoutingDiagnostics: null,
};

const JARVIS_FIELD_ORDER = [
  'cpu', 'gpu', 'cpuTemp', 'gpuTemp', 'vram', 'vramTotal', 'ram', 'ramTotal',
  'gpuPower', 'gpuClock', 'fan1', 'fan2', 'fan3', 'fan4', 'nvme', 'gaming',
];
const JARVIS_FIELD_LABELS = {
  cpu: 'CPU-Last', gpu: 'GPU-Last', cpuTemp: 'CPU-Temperatur', gpuTemp: 'GPU-Temperatur',
  vram: 'VRAM belegt', vramTotal: 'VRAM gesamt', ram: 'RAM belegt', ramTotal: 'RAM gesamt',
  gpuPower: 'GPU-Leistung', gpuClock: 'GPU-Takt', fan1: 'Lüfter 1', fan2: 'Lüfter 2',
  fan3: 'Lüfter 3', fan4: 'Lüfter 4', nvme: 'NVMe-Temperatur', gaming: 'Spielbetrieb',
};

let audioEngine;
let visuals;
let brain;
let bus = null;
let verifier = null;
let telemetryReady = false;
let telemetryHalted = false;
let telemetryTimer = null;
let telemetryQueue = Promise.resolve();
let telemetryHoldUntil = 0;
let testRunning = false;
let abortGateway = null;
let gatewayTimer = null;
let jarvisTimer = null;
let liveTelemetryTimer = null;
let diagnosticsTimer = null;
let toastTimer = null;
let clockTimer = null;
let lastAudioSourceLabel = '';
let barsLastUpdate = -1000;
let voicePttHeld = false;
let voiceTurnView = null;
// Barge-in emits "interrupted" immediately followed by "listening" in the same engine tick.
// Hold the visual interruption state briefly so it is actually visible in the UI.
const INTERRUPTED_VISUAL_HOLD_MS = 500;
let voiceInterruptedUntil = 0;
let voiceInterruptedTimer = null;
const barEls = [];

// ------------------------------------------------------------------ utils
function toast(message, ms = 3200) {
  els.toast.textContent = message;
  els.toast.classList.add('is-visible');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => els.toast.classList.remove('is-visible'), ms);
}

function formatValue(value, kind) {
  if (typeof value === 'number') {
    if (kind === 'int') return fmtInt(value);
    if (kind === 'dec1') return fmt1(value);
    return value.toLocaleString('de-DE');
  }
  return String(value ?? '–');
}

// ------------------------------------------------------------- assistant UI
function addMessage(role, text, meta) {
  const msg = { role, text, ...(meta ? { meta } : {}) };
  state.messages.push(msg);
  const el = document.createElement('div');
  el.className = `msg msg--${role}`;
  if (role === 'tool') {
    el.textContent = text;
  } else {
    const span = document.createElement('span');
    span.className = 'msg-text';
    span.textContent = text;
    el.appendChild(span);
    if (meta) {
      const tag = document.createElement('span');
      tag.className = 'msg-meta';
      tag.textContent = meta;
      el.appendChild(tag);
    }
  }
  els.chat.appendChild(el);
  els.chat.scrollTop = els.chat.scrollHeight;
  return msg;
}

// Voice adapters receive text and phase only. Never pass auth, memory or tools.
function brainState() {
  const fields = state.jarvisStatus?.fields || {};
  const adapter = state.brainRouter?.freeTextAdapter()?.id || 'demo';
  let phase = ({ thinking:'THINKING', tool:'THINKING', speaking:'RESPONDING',
    listening:'LISTENING', error:'ERROR', offline:'OFFLINE' })[state.name] || 'IDLE';
  if (phase === 'IDLE' && (state.brainPreference === 'jarvis' && !state.jarvisConnected
      || adapter === 'jarvis' && fields.mode === 'OFFLINE')) phase = 'OFFLINE';
  return { phase, adapter, connected: state.jarvisConnected, mode: fields.mode,
    provider: adapter === 'jarvis' ? fields.provider : adapter,
    model: adapter === 'jarvis' ? fields.model : adapter === 'gateway' ? state.gatewayConfig?.model : null,
    personal: !!fields.personalReady, id: state.activeJarvisTurn?.id || null };
}
function publishBrain(type, payload = {}) {
  window.dispatchEvent(new CustomEvent('ferrum:brain', {
    detail: Object.freeze({ ...brainState(), type, ...payload }),
  }));
}
function stopBrain() {
  if (!state.activeJarvisTurn && !abortGateway) return;
  interruptCurrentTurn();
  abortGateway = null;
  setState('idle');
}
function visualNowMs() {
  return typeof performance !== 'undefined' && typeof performance.now === 'function' ? performance.now() : Date.now();
}
function clearInterruptedVisualHold() {
  voiceInterruptedUntil = 0;
  if (voiceInterruptedTimer) {
    clearTimeout(voiceInterruptedTimer);
    voiceInterruptedTimer = null;
  }
}
function scheduleInterruptedVisualClear() {
  if (voiceInterruptedTimer) clearTimeout(voiceInterruptedTimer);
  voiceInterruptedTimer = null;
  const remaining = voiceInterruptedUntil - visualNowMs();
  if (remaining <= 0) {
    voiceInterruptedUntil = 0;
    return;
  }
  voiceInterruptedTimer = setTimeout(() => {
    voiceInterruptedTimer = null;
    if (visualNowMs() >= voiceInterruptedUntil) {
      voiceInterruptedUntil = 0;
      renderDisplayState();
    } else {
      scheduleInterruptedVisualClear();
    }
  }, Math.ceil(remaining) + 20);
}
function noteVoiceEngineStateForVisuals(engineState) {
  const normalized = normalizeVoiceState(engineState);
  if (normalized === 'interrupted') {
    voiceInterruptedUntil = visualNowMs() + INTERRUPTED_VISUAL_HOLD_MS;
    scheduleInterruptedVisualClear();
  } else if (normalized === 'listening' && voiceInterruptedUntil > visualNowMs()) {
    scheduleInterruptedVisualClear();
  } else {
    clearInterruptedVisualHold();
  }
}
function displayStateName() {
  if (!state.voiceConnected) return state.name;
  const engineState = normalizeVoiceState(state.voiceEngineState);
  if (engineState === 'interrupted') return 'interrupted';
  if (engineState === 'listening' && voiceInterruptedUntil > visualNowMs()) return 'interrupted';
  return engineState;
}

function renderDisplayState() {
  const name = displayStateName();
  const meta = STATES[name] || STATES.idle;
  document.documentElement.dataset.state = name;
  $$('.js-state-text').forEach((el) => { el.textContent = meta.label; });
  $$('.js-state-code').forEach((el) => { el.textContent = meta.code; });
  if (els.neuralCaption) els.neuralCaption.textContent = NEURAL_CAPTIONS[name] || '';
  visuals?.wake?.();
}

function setState(name) {
  if (!STATES[name]) return;
  // Internal demo flow state; the visible state follows the Voice Engine while connected.
  state.name = name;
  $('#brain-stop').hidden = !((state.activeJarvisTurn || abortGateway) && ['thinking','speaking','tool'].includes(name));
  publishBrain('state');
  renderDisplayState();
}

function setConcept(next) {
  if (!CONCEPTS.includes(next)) return;
  state.concept = next;
  document.documentElement.dataset.concept = next;
  els.app.dataset.concept = next;
  $$('.concept-btn').forEach((btn) => {
    const on = btn.dataset.setConcept === next;
    btn.classList.toggle('is-active', on);
    btn.setAttribute('aria-pressed', String(on));
  });
  visuals.setConcept(next);
  requestAnimationFrame(() => visuals.resizeActive());
}

function startClock() {
  const tick = () => {
    if (document.hidden) return;
    els.clock.textContent = new Date().toLocaleTimeString('de-DE', { hour12: false });
  };
  tick();
  clockTimer = setInterval(tick, 1000);
}

// ------------------------------------------------------------------ TTS
function cancelTts() {
  try { window.speechSynthesis?.cancel(); } catch { /* ignore */ }
}

function speakText(text) {
  return new Promise((resolve) => {
    if (!state.ttsEnabled || !('speechSynthesis' in window)) { resolve(false); return; }
    try {
      const synth = window.speechSynthesis;
      synth.cancel();
      const utterance = new SpeechSynthesisUtterance(text.replace(/[•·]/g, ' '));
      utterance.lang = 'de-DE';
      utterance.rate = 1.02;
      utterance.pitch = 0.95;
      const voices = synth.getVoices();
      const voice = voices.find((v) => /^de/i.test(v.lang) && /thorsten|stefan|markus|conrad|male/i.test(v.name))
        || voices.find((v) => /^de/i.test(v.lang));
      if (voice) utterance.voice = voice;
      let done = false;
      const finish = () => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        resolve(true);
      };
      const timer = setTimeout(finish, Math.min(14000, 4000 + text.length * 75));
      utterance.onend = finish;
      utterance.onerror = finish;
      synth.speak(utterance);
    } catch {
      resolve(false);
    }
  });
}

// --------------------------------------------------------- telemetry: state
const LIVE_SENSOR_KEYS = [
  'cpuLoadPct', 'gpuLoadPct', 'vramUsedGb', 'vramLoadPct', 'ramUsedGb', 'ramLoadPct',
  'cpuTempC', 'gpuTempC', 'airflowMode', 'airflowRpm', 'airflowLoadPct', 'airflowTempC',
  'gamingState', 'fpsCap', 'securityState', 'wallpaperState', 'naveeState', 'embeddedState',
];

function applyTelemetry(payload, { live = false } = {}) {
  if (!payload) return;
  state.lastPayload = payload;
  $$('[data-bind]').forEach((el) => {
    const key = el.dataset.bind;
    if (key in payload) el.textContent = formatValue(payload[key], el.dataset.fmt);
  });
  $$('[data-bar]').forEach((el) => {
    const raw = payload[el.dataset.bar];
    const v = raw === null ? NaN : Number(raw);
    if (Number.isFinite(v)) el.style.width = `${clamp(v, 0, 100)}%`;
    else if (live) el.style.width = '0%';
  });
  $$('[data-temp]').forEach((el) => {
    const raw = payload[el.dataset.temp];
    const v = raw === null ? NaN : Number(raw);
    if (Number.isFinite(v)) {
      const pct = clamp(((v - 30) / 50) * 100, 0, 100);
      el.style.width = `${pct}%`;
      el.style.background = pct > 72 ? '#ff5347' : pct > 50 ? '#ffc247' : '';
    } else if (live) {
      el.style.width = '0%';
      el.style.background = '';
    }
  });
  syncGamingMode();
}

function setTestButtons(enabled) {
  for (const btn of [els.btnTamper, els.btnReplay, els.btnStale]) btn.disabled = !enabled;
}

function updateVerificationUI(evt) {
  const { envelope, result, timingMs, kind } = evt;
  const ok = result.ok;
  els.verifyBadge.dataset.status = ok ? 'ok' : 'bad';
  els.verifyBadge.textContent = ok ? 'GÜLTIG' : 'ABGELEHNT';
  els.verifyResult.dataset.status = ok ? 'ok' : 'bad';
  const title = document.createElement('b');
  title.textContent = ok ? `GÜLTIG · ${KIND_LABELS[kind] || 'Prüfung'}` : String(result.reason);
  const detail = document.createElement('span');
  detail.textContent = ok
    ? `${result.detail} Seq ${envelope.seq}.`
    : `${result.detail} Seq ${envelope.seq}, Quelle ${envelope.source}.`;
  els.verifyResult.replaceChildren(title, detail);
  els.tSeq.textContent = String(envelope.seq);
  els.tAge.textContent = Number.isFinite(result.ageMs) ? `${Math.max(0, Math.round(result.ageMs))} ms` : '–';
  els.tLatency.textContent = `${timingMs.toFixed(2)} ms`;

  const row = document.createElement('div');
  const stamp = new Date().toLocaleTimeString('de-DE', { hour12: false });
  const code = document.createElement('span');
  code.className = ok ? 'log-ok' : 'log-bad';
  code.textContent = `${stamp}  Seq ${String(envelope.seq).padStart(3, '0')}  ${ok ? 'GÜLTIG' : result.reason}`;
  row.appendChild(code);
  els.telemetryLog.appendChild(row);
  while (els.telemetryLog.children.length > 6) els.telemetryLog.firstElementChild.remove();
  els.telemetryLog.scrollTop = els.telemetryLog.scrollHeight;
}

function onTelemetry(evt) {
  const { envelope, result, timingMs, kind } = evt;
  // Live J04SIG2 snapshots own the feed; ignore demo ticks until live expires.
  if (kind === 'tick' && state.telemetryLive) return;
  const ok = result.ok;
  state.lastVerification = {
    ok,
    reason: result.reason,
    detail: result.detail,
    ageMs: Number.isFinite(result.ageMs) ? result.ageMs : null,
    seq: envelope.seq,
    timingMs,
    kind,
    at: Date.now(),
  };
  if (kind === 'tick' && ok) {
    state.lastValidEnvelope = envelope;
    if (!state.telemetryLive) applyTelemetry(envelope.payload);
    setTestButtons(true);
  }
  updateVerificationUI(evt);
}

function queueTelemetry(task) {
  const run = telemetryQueue.then(task, task);
  telemetryQueue = run.catch(() => {});
  return run;
}

function handleTelemetryFailure(err) {
  telemetryHalted = true;
  telemetryReady = false;
  clearTimeout(telemetryTimer);
  setTestButtons(false);
  els.verifyBadge.dataset.status = 'bad';
  els.verifyBadge.textContent = 'FEHLER';
  els.verifyResult.dataset.status = 'bad';
  const b = document.createElement('b');
  b.textContent = 'TELEMETRIEFEHLER';
  const s = document.createElement('span');
  s.textContent = err?.message || 'Unbekannter Fehler im Demo-Bus.';
  els.verifyResult.replaceChildren(b, s);
  addMessage('tool', `telemetry.bus · Fehler: ${err?.message || 'unbekannt'}`);
}

async function doTickTask() {
  const t0 = performance.now();
  const env = await bus.nextValid();
  const res = await verifier.verify(env);
  const timingMs = performance.now() - t0;
  onTelemetry({ envelope: env, result: res, timingMs, kind: 'tick' });
}

function scheduleTick(ms) {
  clearTimeout(telemetryTimer);
  if (telemetryHalted) return;
  telemetryTimer = setTimeout(runScheduledTick, Math.max(50, ms));
}

async function runScheduledTick() {
  if (telemetryHalted) return;
  if (state.telemetryLive) return;
  if (testRunning || performance.now() < telemetryHoldUntil) {
    scheduleTick(Math.max(150, telemetryHoldUntil - performance.now() + 60));
    return;
  }
  try {
    await queueTelemetry(doTickTask);
  } catch (err) {
    handleTelemetryFailure(err);
    return;
  }
  scheduleTick(1250 + Math.random() * 300);
}

async function initTelemetry() {
  try {
    bus = new SyntheticCoreBus();
    await bus.init();
    verifier = new EnvelopeVerifier({ publicKey: bus.publicKey, fingerprint: bus.fingerprint });
    els.keyFingerprint.textContent = `ferrum-demo:${bus.fingerprint}`;
    telemetryReady = true;
    await queueTelemetry(doTickTask);
    scheduleTick(1400 + Math.random() * 300);
  } catch (err) {
    handleTelemetryFailure(err);
  }
}

async function verifyFresh() {
  if (!telemetryReady) return null;
  return queueTelemetry(async () => {
    const t0 = performance.now();
    const env = await bus.nextValid();
    const res = await verifier.verify(env);
    const timingMs = performance.now() - t0;
    onTelemetry({ envelope: env, result: res, timingMs, kind: 'tick' });
    return res;
  });
}

async function runTest(kind) {
  if (!telemetryReady) { toast('Telemetrie ist nicht bereit.'); return null; }
  if (!['tamper', 'replay', 'stale'].includes(kind)) return null;
  if (testRunning) return state.lastVerification ? { ...state.lastVerification } : null;
  if (!state.lastValidEnvelope) { toast('Noch kein gültiges Paket empfangen. Warte einen Moment.'); return null; }

  testRunning = true;
  clearTimeout(telemetryTimer);
  telemetryHoldUntil = performance.now() + 2700;
  try {
    await queueTelemetry(async () => {
      let env;
      if (kind === 'tamper') env = bus.createTampered(state.lastValidEnvelope);
      else if (kind === 'replay') env = bus.createReplay(state.lastValidEnvelope);
      else env = await bus.createStale();
      const t0 = performance.now();
      const res = await verifier.verify(env);
      const timingMs = performance.now() - t0;
      onTelemetry({ envelope: env, result: res, timingMs, kind });
    });
  } catch (err) {
    handleTelemetryFailure(err);
    testRunning = false;
    return null;
  }
  testRunning = false;
  telemetryHoldUntil = performance.now() + 2700;
  scheduleTick(2700);
  return state.lastVerification ? { ...state.lastVerification } : null;
}

// ---------------------------------------------------------------- approval
function askApproval(proposal) {
  state.pendingApproval = proposal;
  setState('approval');
  els.approvalText.textContent = proposal.action.approvalText;
  els.approval.hidden = false;
  els.chat.scrollTop = els.chat.scrollHeight;
  requestAnimationFrame(() => { els.chat.scrollTop = els.chat.scrollHeight; });
}

function appendAudit(text) {
  const stamp = new Date().toLocaleTimeString('de-DE', { hour12: false });
  els.cmdAudit.textContent = `${stamp} · ${text}`;
  const row = document.createElement('div');
  const span = document.createElement('span');
  span.className = 'log-audit';
  span.textContent = `${stamp}  AUDIT  ${text}`;
  row.appendChild(span);
  els.telemetryLog.appendChild(row);
  while (els.telemetryLog.children.length > 6) els.telemetryLog.firstElementChild.remove();
  els.telemetryLog.scrollTop = els.telemetryLog.scrollHeight;
}

function applyEffect(action) {
  if (!bus) return;
  const preview = action.type === 'airflow.setMode'
    ? bus.setAirflowMode(action.mode)
    : action.type === 'gaming.setMode' ? bus.setGamingState(action.mode) : null;
  // Synthetic demo effects must not overwrite live J04SIG2 sensor values.
  if (preview && !state.telemetryLive) applyTelemetry(preview);
}

async function resolveApproval(approved) {
  if (!state.pendingApproval || state.resolvingApproval) return;
  state.resolvingApproval = true;
  const proposal = state.pendingApproval;
  state.pendingApproval = null;
  els.approval.hidden = true;

  if (!approved) {
    appendAudit(`${proposal.tool} · abgelehnt`);
    addMessage('tool', `${proposal.tool} · Freigabe abgelehnt · keine Änderung`);
    addMessage('assistant', 'Freigabe abgelehnt. Es wurde nichts geändert.');
    setState('idle');
    state.resolvingApproval = false;
    return;
  }

  setState('tool');
  addMessage('tool', `${proposal.tool} · Freigabe erteilt · Demo-Effekt angewendet`);
  applyEffect(proposal.action);
  appendAudit(`${proposal.tool} → ${proposal.action.mode} · freigegeben`);
  setState('success');
  const text = proposal.action.type === 'airflow.setMode'
    ? `Airflow steht jetzt auf „${proposal.action.mode}“ (synthetischer Demo-Effekt, im Audit-Vermerk eingetragen). Die nächsten signierten Pakete tragen diesen Wert.`
    : `Gaming-Profil „${proposal.action.mode}“ ist jetzt aktiv (synthetischer Demo-Effekt, im Audit-Vermerk eingetragen).`;
  addMessage('assistant', text);
  await sleep(900);
  if (!state.pendingApproval && state.name === 'success') setState('idle');
  state.resolvingApproval = false;
}

async function handleApprovalText(text) {
  const q = text.toLowerCase().trim();
  if (/^(ja|ja,?\s*bitte|freigeben|freigabe(\s+erteilen)?|bestätigen|bestaetigen|ok|okay|erlaubt|zustimmen)\b/.test(q)) {
    await resolveApproval(true);
    return true;
  }
  if (/^(nein|nein,?\s*danke|ablehnen|abbrechen|stopp|stop|cancel|nicht)\b/.test(q)) {
    await resolveApproval(false);
    return true;
  }
  addMessage('assistant', 'Es ist noch ein Vorschlag offen. Bitte gib ihn frei oder lehne ihn ab – über die Schaltflächen oder mit „freigeben“ bzw. „ablehnen“.');
  return false;
}

// ------------------------------------------------------------- answer flows
async function finishSpeaking(text, myTurn) {
  addMessage('assistant', text);
  setState('speaking');
  if (state.ttsEnabled) {
    await speakText(text);
    await sleep(180);
  } else {
    await sleep(Math.min(2200, 850 + text.length * 9));
  }
  if (myTurn !== state.turnSeq) return;
  setState('success');
  await sleep(800);
  if (myTurn !== state.turnSeq) return;
  if (state.name === 'success') setState('idle');
}

async function runTour(myTurn) {
  setState('listening');
  addMessage('tool', 'demo.tour · Sequenz gestartet');
  await sleep(850);
  if (myTurn !== state.turnSeq) return;

  setState('thinking');
  addMessage('tool', 'plan.read · 4 Demo-Schritte');
  await sleep(800);
  if (myTurn !== state.turnSeq) return;

  setState('tool');
  addMessage('tool', 'telemetry.verify · frisches Paket');
  const res = await verifyFresh();
  await sleep(500);
  if (myTurn !== state.turnSeq) return;

  const p = state.lastPayload;
  const summary = res?.ok && p
    ? `Paket Seq ${res.seq} ist gültig. Der Demo-Kern meldet: CPU ${fmtInt(p.cpuLoadPct)} %, GPU ${fmtInt(p.gpuLoadPct)} %, VRAM ${fmt1(p.vramUsedGb)} von 10 GB, Airflow „${p.airflowMode}“.`
    : 'Die Telemetrieprüfung war in diesem Lauf nicht erfolgreich. Bitte die Anzeige prüfen.';

  setState('speaking');
  addMessage('assistant', `Demo-Tour: ${summary}`, 'TOUR');
  if (state.ttsEnabled) {
    await speakText(`Demo-Tour. ${summary}`);
    await sleep(250);
  } else {
    await sleep(1900);
  }
  if (myTurn !== state.turnSeq) return;

  const mode = p?.airflowMode === 'Silent' ? 'Auto' : 'Silent';
  const proposal = {
    tool: 'airflow.setMode',
    action: {
      type: 'airflow.setMode',
      mode,
      approvalText: `Aktion: Airflow-Modus → „${mode}“ (synthetische Demo). Wirkung: nur die Anzeige in diesem Prototyp, keine echte Hardware. Die Freigabe gilt einmalig für diese Aktion.`,
    },
  };
  addMessage('tool', `approval.request · airflow.setMode → ${mode}`);
  addMessage('assistant', `Letzter Schritt: Ich schlage vor, Airflow auf „${mode}“ zu stellen. Das ist eine synthetische Demo-Aktion und braucht deine einmalige Freigabe. Nutze die Schaltfläche oder tippe „freigeben“.`);
  askApproval(proposal);
}

// ------------------------------------------------- E01-A: components / diagnostics
const COMPONENT_META = [
  { id: 'evolution-gateway', label: 'Evolution Gateway' },
  { id: 'ferrum-jarvis', label: 'JARVIS Gehirn' },
  { id: 'system-bridge', label: 'System Bridge / Telemetrie' },
  { id: 'j04-wallpaper', label: 'J04 Wallpaper' },
  { id: 'airflow-control', label: 'Airflow Control' },
  { id: 'nexus', label: 'Nexus / ESP32-P4' },
  { id: 'voice', label: 'Sprache' },
  { id: 'evolution-ui', label: 'Evolution UI' },
  { id: 'free-claude-code', label: 'Free Claude Code' },
];

function initComponents() {
  state.components = {
    'evolution-gateway': { connection: 'connecting', detail: 'wird geprüft' },
    'ferrum-jarvis': { connection: 'disconnected', configured: false, detail: 'nicht konfiguriert' },
    'system-bridge': { connection: 'disconnected', configured: false, detail: 'E01-B · Demo-Daten aktiv' },
    'j04-wallpaper': { connection: 'disconnected', configured: false, detail: 'J04SIG2 v2 · nicht gekoppelt' },
    'airflow-control': { connection: 'disconnected', configured: false, detail: 'nicht angebunden (Demo-Werte)' },
    'nexus': { connection: 'disconnected', configured: false, detail: 'nicht angebunden (Konzept)' },
    'voice': { connection: 'connected', detail: 'Browser-Sprache aktiv · Voice Engine vorbereitet' },
    'evolution-ui': { connection: 'connected', detail: `UI E01-A · Vertrag ${PROTO} · ${CONTRACT_RELEASE}` },
    'free-claude-code': { connection: 'disconnected', configured: false, detail: 'nicht verbunden' },
  };
}

function setComponent(id, patch) {
  state.components[id] = { ...(state.components[id] || {}), ...patch };
  renderComponents();
}

function renderComponents() {
  renderConceptStatus();
  if (!els.componentList) return;
  els.componentList.replaceChildren();
  for (const meta of COMPONENT_META) {
    const comp = state.components[meta.id] || { connection: 'disconnected', detail: '' };
    const row = document.createElement('div');
    row.className = 'component-row';
    const name = document.createElement('span');
    name.className = 'component-name';
    name.textContent = meta.label;
    const badge = document.createElement('span');
    badge.className = 'conn-badge';
    badge.dataset.status = comp.connection || 'disconnected';
    badge.textContent = CONNECTION_LABELS[comp.connection] || comp.connection || '–';
    const detail = document.createElement('span');
    detail.className = 'component-detail';
    detail.textContent = comp.detail || '';
    row.append(name, badge, detail);
    els.componentList.appendChild(row);
  }
}

function renderConceptStatus() {
  const live = state.telemetryLive?.snapshot;
  if (els.subCoreDetail) {
    els.subCoreDetail.textContent = live
      ? `Live-Bus · ${live.trust} · ${live.source}`
      : 'Demo-Bus aktiv · ECDSA P-256';
  }
  if (els.subWallpaperDetail) els.subWallpaperDetail.textContent = 'nicht gekoppelt';
  if (els.subNexusDetail) els.subNexusDetail.textContent = 'nicht angebunden';
  const setTag = (name, text) => {
    const el = document.querySelector(`[data-tag="${name}"]`);
    if (el) el.textContent = text;
  };
  setTag('gpu', live ? 'Live/System' : 'Demo');
  const gpuSuffix = document.querySelector('#gpu-source-suffix');
  if (gpuSuffix) gpuSuffix.textContent = live ? 'Live' : 'Demo';
  setTag('gaming', live ? 'System' : 'Demo');
  setTag('security', 'J04SIG2');
  setTag('wallpaper', live ? 'Live' : 'Demo');
  setTag('navee', 'Offen');
  setTag('embedded', live ? 'System' : 'Demo');
  if (els.airflowTag) els.airflowTag.textContent = live ? 'Live/System' : 'Demo';
}

function setTelemetrySourceUI() {
  const live = state.telemetryLive?.snapshot;
  if (els.liveBadge) {
    els.liveBadge.dataset.source = live ? 'live' : 'demo';
    els.liveBadge.title = live
      ? `Live-Snapshot von ${live.source} (trust: ${live.trust})`
      : 'Synthetische Demo-Daten, keine echten Systemwerte';
  }
  if (els.liveBadgeText) {
    els.liveBadgeText.textContent = live ? `LIVE · ${String(live.trust).toUpperCase()}` : 'SENSOREN · DEMO';
  }
  if (els.indSource) els.indSource.textContent = live ? live.source : 'ferrum-core-demo';
  if (els.indBus) els.indBus.textContent = live ? `J04SIG2 · ${live.trust}` : 'Telemetrie v1 · Demo';
  if (els.telemetrySourceDetail) {
    els.telemetrySourceDetail.textContent = live
      ? `Live · ${live.source} · trust=${live.trust} · seq=${live.seq} · Schema ${live.schema}`
      : 'Demo · synthetisch · ferrum-core-demo (keine echten Systemwerte) · Vertrag bereit für J04SIG2-Live-Snapshots';
  }
  const verifySource = document.querySelector('#verify-source');
  if (verifySource) verifySource.textContent = live ? live.source : 'ferrum-core-demo';
  const fingerprintLabel = document.querySelector('#key-fingerprint-label');
  if (fingerprintLabel) fingerprintLabel.textContent = live ? 'Signaturquelle (Live):' : 'Sitzungsschlüssel (Demo):';
  if (els.keyFingerprint) {
    els.keyFingerprint.textContent = live
      ? live.trust
      : bus?.fingerprint ? `ferrum-demo:${bus.fingerprint}` : '…';
  }
  const note = document.querySelector('#telemetry-note');
  if (note) {
    note.textContent = live
      ? `J04SIG2-Live-Snapshot · Quelle ${live.source} · TTL ${Math.round((live.staleAfterMs || 5000) / 1000)} s · fehlende Sensoren erscheinen als –.`
      : 'ECDSA P-256 / SHA-256 · TTL 5 s · Sequenzschutz. Schlüssel und Daten sind synthetisch und nur für diese Sitzung.';
  }
  renderConceptStatus();
}

/** Ingests a live telemetry snapshot (e.g. from J04SIG2 / System Bridge). */
function ingestLiveTelemetry(snapshot) {
  const check = validateTelemetrySnapshot(snapshot);
  if (!check.ok) return { ok: false, code: check.code, error: check.error };
  if (!snapshot.live) return { ok: false, code: 'invalid_request', error: 'Snapshot ist nicht als live markiert' };
  const age = typeof snapshot.ageMs === 'number' ? Math.max(0, snapshot.ageMs) : 0;
  if (snapshot.staleAfterMs && age > snapshot.staleAfterMs) {
    return { ok: false, code: 'telemetry_stale', error: 'Snapshot ist älter als staleAfterMs' };
  }
  const values = { ...(snapshot.values || {}) };
  if (Number.isFinite(values.vramUsedGb) && Number.isFinite(values.vramTotalGb) && values.vramTotalGb > 0) {
    values.vramLoadPct = clamp((values.vramUsedGb / values.vramTotalGb) * 100, 0, 100);
  }
  if (Number.isFinite(values.ramUsedGb) && Number.isFinite(values.ramTotalGb) && values.ramTotalGb > 0) {
    values.ramLoadPct = clamp((values.ramUsedGb / values.ramTotalGb) * 100, 0, 100);
  }
  for (const key of LIVE_SENSOR_KEYS) {
    if (!(key in values)) values[key] = null;
  }
  const wasLive = !!state.telemetryLive;
  state.telemetryLive = { snapshot, receivedAt: Date.now() };
  clearTimeout(telemetryTimer);
  clearTimeout(state.liveTimeout);
  state.liveTimeout = setTimeout(() => {
    if (!state.telemetryLive) return;
    state.telemetryLive = null;
    state.liveTimeout = null;
    setComponent('system-bridge', { connection: 'disconnected', configured: false, detail: 'E01-B · Demo-Daten aktiv' });
    setTelemetrySourceUI();
    renderCapabilities();
    scheduleTick(250);
  }, Math.max(500, snapshot.staleAfterMs - age));
  if (!wasLive) els.telemetryLog.replaceChildren();
  setTestButtons(false);
  applyTelemetry(values, { live: true });
  setComponent('system-bridge', {
    connection: 'connected',
    configured: true,
    detail: `J04SIG2 · ${snapshot.source} · ${snapshot.trust}`,
  });
  els.verifyBadge.dataset.status = 'ok';
  els.verifyBadge.textContent = 'LIVE';
  els.verifyResult.dataset.status = 'ok';
  const title = document.createElement('b');
  title.textContent = `LIVE · ${snapshot.trust}`;
  const detail = document.createElement('span');
  detail.textContent = `Quelle ${snapshot.source} · Seq ${snapshot.seq} · Alter ${Math.round(age)} ms.`;
  els.verifyResult.replaceChildren(title, detail);
  els.tSeq.textContent = String(snapshot.seq ?? 0);
  els.tAge.textContent = `${Math.round(age)} ms`;
  els.tLatency.textContent = 'Live';
  setTelemetrySourceUI();
  return { ok: true, mode: 'live', trust: snapshot.trust, source: snapshot.source };
}

function updateBrainLabel() {
  if (!els.brainLabel) return;
  const adapter = state.brainRouter?.freeTextAdapter();
  let text = 'DEMO-BRAIN · LOKAL · DETERMINISTISCH';
  if (state.brainRouter && adapter && adapter.id !== 'demo') {
    if (adapter.id === 'jarvis') {
      const f = state.jarvisStatus?.fields || {};
      text = [f.mode, f.mode === 'HYBRID' ? f.policy : f.provider || 'JARVIS', f.model, f.personalReady ? 'Gedächtnis aktiv' : 'Ohne Gedächtnis'].filter(Boolean).join(' · ');
    } else {
      text = `GATEWAY · ${state.gatewayConfig?.model || 'Modell'} · 127.0.0.1`;
    }
  } else if (state.brainRouter && state.brainPreference === 'demo' && state.gatewayStatus === 'connected') {
    text = 'DEMO-BRAIN · LOKAL · AUSWAHL DEMO';
  }
  const explicit = state.brainPreference === 'jarvis';
  if (explicit && !state.jarvisConnected) text = 'JARVIS · OFFLINE · Keine Weiterleitung';
  const live = explicit || adapter?.id === 'jarvis';
  const mode = $('#brain-mode');
  $('#assistant-title').textContent = live ? 'JARVIS' : adapter?.id === 'gateway' ? 'Gateway' : 'FERRUM · Demo';
  $('#brain-route').value = state.brainPreference;
  mode.disabled = !live || !state.jarvisConnected;
  if (state.jarvisStatus?.fields?.mode) mode.value = state.jarvisStatus.fields.mode;
  mode.querySelector('[value="ONLINE"], option:last-child').disabled = !state.jarvisStatus?.fields?.fccOptIn;
  $('#brain-reset').hidden = !live;
  $('#chips').hidden = live;
  els.prompt.placeholder = live ? 'JARVIS fragen …' : 'Frage oder Befehl …';
  if (els.brainLabel.textContent !== text) {
    els.brainLabel.textContent = text;
    publishBrain('state');
  }
}

function setGatewayStatus(status, detail) {
  state.gatewayStatus = status;
  state.gatewayDetail = detail;
  els.gatewayStatus.dataset.status = status;
  const labels = {
    connected: 'Gateway verbunden',
    disconnected: 'Gateway getrennt',
    demo: 'Demo-Betrieb',
    connecting: 'Gateway prüfen',
    degraded: 'Gateway eingeschränkt',
  };
  els.gatewayStatusText.textContent = labels[status] || status;
  els.gatewayStatus.title = detail;
  if (els.gatewayDetail) els.gatewayDetail.textContent = detail;
  if (els.connectionDetail) els.connectionDetail.textContent = detail;
  setComponent('evolution-gateway', {
    connection: status === 'connected' ? 'connected' : status === 'connecting' ? 'connecting' : 'disconnected',
    detail: status === 'connected' ? `${state.gatewayConfig?.gatewayUrl || location.origin} · Bearer-Token · Vertrag v1` : detail,
  });
  if (status !== 'connected') {
    state.jarvisConnected = false;
    setComponent('ferrum-jarvis', {
      connection: 'disconnected',
      detail: state.jarvisStatus?.detail || 'Gateway nicht verbunden',
    });
  }
  updateBrainLabel();
}

function gatewayFallbackText() {
  return 'Kein Gehirn verbunden (JARVIS nicht konfiguriert, Gateway getrennt). Der Demo-Brain bleibt aktiv: Frage nach „Status“, „Demo-Tour“ oder „Airflow auf Silent“. Details stehen unter „Diagnose“.';
}

async function refreshGatewayInfo() {
  if (!state.gatewayClient || state.gatewayStatus !== 'connected') return;
  try {
    const caps = await state.gatewayClient.getJson('/v1/capabilities');
    const capsCheck = validateEnvelope(caps);
    if (capsCheck.ok && caps.type === 'capabilities') {
      state.gatewayCapabilities = caps.data;
      for (const comp of caps.data.components || []) {
        if (['evolution-gateway', 'system-bridge', 'j04-wallpaper'].includes(comp.component)) {
          setComponent(comp.component, {
            connection: comp.component === 'evolution-gateway' ? 'connected' : (comp.connection || 'disconnected'),
            configured: !!comp.configured,
            detail: comp.detail || (comp.protocol ? `Vertrag ${comp.protocol}` : ''),
          });
        }
      }
    }
    const diag = await state.gatewayClient.getJson('/v1/diagnostics');
    const diagCheck = validateEnvelope(diag);
    if (diagCheck.ok && diag.type === 'diagnostics') state.gatewayDiagnostics = diag.data;
  } catch {
    // Diagnostics are optional; a failure here does not mark the gateway down.
  }
  renderCapabilities();
}

function renderCapabilities() {
  if (!els.capabilitiesList) return;
  const uiCaps = [
    'streaming', 'selftest', 'diagnostics', 'capabilities', 'connection.backoff',
    'connection.manual-pause', 'telemetry.demo', 'telemetry.live.prepared',
    'voice.browser', 'voice.engine.prepared', 'renderer.adaptive-fps',
    'renderer.idle-reduction', 'renderer.visibility-pause', 'renderer.gaming-mode',
    'concepts.a', 'concepts.b', 'concepts.c',
  ];
  const gatewayCaps = state.gatewayCapabilities?.capabilities || [];
  const jarvisCaps = state.jarvisCapabilities?.capabilities || [];
  els.capabilitiesList.replaceChildren();
  const groups = [['UI', uiCaps], ['Gateway', gatewayCaps], ['JARVIS', jarvisCaps]];
  for (const [label, caps] of groups) {
    const group = document.createElement('div');
    group.className = 'cap-group';
    const head = document.createElement('span');
    head.className = 'cap-group-label';
    head.textContent = `${label} (${caps.length})`;
    group.appendChild(head);
    if (!caps.length) {
      const none = document.createElement('span');
      none.className = 'cap-empty';
      none.textContent = label === 'JARVIS'
        ? (state.jarvisConnected ? 'keine Angaben' : 'nicht verbunden')
        : label === 'Gateway' ? 'nicht verbunden' : '–';
      group.appendChild(none);
    }
    for (const cap of caps) {
      const chip = document.createElement('span');
      chip.className = 'cap-chip';
      chip.textContent = cap;
      group.appendChild(chip);
    }
    els.capabilitiesList.appendChild(group);
  }
  if (els.capabilitiesSource) {
    els.capabilitiesSource.textContent = state.gatewayStatus === 'connected'
      ? `Vertrag ${state.gatewayCapabilities?.contract || PROTO} ${state.gatewayCapabilities?.release || ''}`.trim()
      : 'lokal';
  }
}

function updateJarvisUI(data) {
  if (!data) {
    const comp = state.components['ferrum-jarvis'];
    if (els.jarvisDetail) {
      els.jarvisDetail.textContent = state.gatewayStatus === 'connected'
        ? (comp?.detail || 'nicht konfiguriert')
        : 'Gateway nicht verbunden.';
    }
    if (els.jarvisMode) els.jarvisMode.disabled = true;
    if (els.jarvisModeApply) els.jarvisModeApply.disabled = true;
    if (els.jarvisModel) els.jarvisModel.disabled = true;
    if (els.jarvisModelApply) els.jarvisModelApply.disabled = true;
    return;
  }
  const configured = data.configured !== false;
  const connected = data.connection === 'connected';
  if (!connected) {
    state.jarvisTelemetry = null;
    state.jarvisTelemetryError = null;
  }
  const detail = data.detail || (configured ? (connected ? 'verbunden' : 'getrennt') : 'nicht konfiguriert');
  setComponent('ferrum-jarvis', {
    connection: connected ? 'connected' : 'disconnected',
    configured,
    detail,
  });
  if (els.jarvisDetail) {
    const mode = data.fields?.mode;
    const modeHint = connected && ['ECO', 'GAMING', 'OFFLINE'].includes(mode)
      ? ' · Modellfragen in LOCAL und HYBRID, ONLINE mit Freigabe. Systemfragen gehen auch in ECO.'
      : '';
    els.jarvisDetail.textContent = connected
      ? `Verbunden über ${JARVIS_PROTOCOL} · ${detail}${modeHint}`
      : configured
        ? `Konfiguriert, aber nicht verbunden: ${detail}`
        : `${detail} · Nutzung über [jarvis] in der Gateway-Konfiguration oder FERRUM_JARVIS_BIN aktivierbar.`;
  }
  if (els.jarvisMode) {
    els.jarvisMode.disabled = !connected;
    if (data.fields?.mode) els.jarvisMode.value = data.fields.mode;
  }
  if (els.jarvisModeApply) els.jarvisModeApply.disabled = !connected;
  if (els.jarvisModel) {
    els.jarvisModel.disabled = !connected;
    const activeModel = data.fields?.gpuEnabled === false ? 'cpu' : data.fields?.gpuModel;
    if (activeModel && [...els.jarvisModel.options].some((o) => o.value === activeModel)) {
      els.jarvisModel.value = activeModel;
    }
  }
  if (els.jarvisModelApply) els.jarvisModelApply.disabled = !connected;
}

async function refreshJarvis() {
  clearTimeout(jarvisTimer);
  if (!state.gatewayClient || state.gatewayStatus !== 'connected' || !state.jarvisAdapter) {
    state.jarvisConnected = false;
    updateJarvisUI(null);
    updateBrainLabel();
    return;
  }
  try {
    const env = await state.jarvisAdapter.status();
    const check = validateEnvelope(env);
    if (check.ok && env.type === 'component.status') {
      state.jarvisStatus = { ...env.data, contractId: env.id };
      state.jarvisConnected = env.data.connection === 'connected' && env.data.configured !== false;
      updateJarvisUI(env.data);
      if (state.jarvisConnected) {
        try {
          const capsEnv = await state.jarvisAdapter.capabilitiesInfo();
          if (validateEnvelope(capsEnv).ok && capsEnv.type === 'capabilities') {
            state.jarvisCapabilities = capsEnv.data;
          }
        } catch {
          state.jarvisCapabilities = null;
        }
      } else {
        state.jarvisCapabilities = null;
      }
    }
  } catch (err) {
    state.jarvisConnected = false;
    state.jarvisCapabilities = null;
    state.jarvisStatus = { connection: 'disconnected', configured: true, detail: err.message };
    updateJarvisUI(state.jarvisStatus);
  }
  renderCapabilities();
  updateBrainLabel();
  if (!document.hidden) {
    jarvisTimer = setTimeout(() => { refreshJarvis(); }, 8000);
  }
}

function syncGamingMode() {
  const auto = state.lastPayload?.gamingState === 'Fokus';
  const effective = state.jarvisStatus?.fields?.mode === 'GAMING' || (state.gamingManual === null ? auto : state.gamingManual);
  if (effective !== state.gamingMode) {
    state.gamingMode = effective;
  }
  refreshRendererStats();
}

// ------------------------------------------------- render profiles & prefs
const RENDER_PREFS_KEY = 'ferrum.v03.render';

function loadRenderPrefs() {
  try {
    const raw = JSON.parse(window.localStorage?.getItem(RENDER_PREFS_KEY) || 'null');
    if (raw && typeof raw === 'object') {
      state.renderPrefs = {
        profile: normalizeRenderProfile(raw.profile),
        gamingFps: [0, 15, 24, 30].includes(Number(raw.gamingFps)) ? Number(raw.gamingFps) : DEFAULT_GAMING_FPS,
        customFps: Number.isFinite(Number(raw.customFps)) ? clamp(Math.round(Number(raw.customFps)), 5, 144) : DEFAULT_CUSTOM_FPS,
      };
    }
  } catch { /* localStorage nicht verfügbar */ }
}

function saveRenderPrefs() {
  try { window.localStorage?.setItem(RENDER_PREFS_KEY, JSON.stringify(state.renderPrefs)); } catch { /* ignore */ }
}

function applyRenderProfile() {
  const prefs = state.renderPrefs;
  visuals?.setRenderProfile?.(prefs.profile, { gamingFps: prefs.gamingFps, customFps: prefs.customFps });
  if (els.renderProfile) els.renderProfile.value = prefs.profile;
  if (els.vsProfile) els.vsProfile.value = prefs.profile;
  if (els.vsGamingFps) els.vsGamingFps.value = String(prefs.gamingFps);
  if (els.vsCustomFps) els.vsCustomFps.value = String(prefs.customFps);
  if (els.vsCustomFpsValue) els.vsCustomFpsValue.textContent = String(prefs.customFps);
  if (els.vsGamingFpsRow) els.vsGamingFpsRow.hidden = prefs.profile !== 'gaming';
  if (els.vsCustomFpsRow) els.vsCustomFpsRow.hidden = prefs.profile !== 'custom';
  refreshRendererStats();
}

function setRenderProfile(profile) {
  state.renderPrefs.profile = normalizeRenderProfile(profile);
  saveRenderPrefs();
  applyRenderProfile();
}

function setRenderProfileOptions({ gamingFps, customFps } = {}) {
  if (gamingFps !== undefined) {
    const n = Number(gamingFps);
    state.renderPrefs.gamingFps = [0, 15, 24, 30].includes(n) ? n : DEFAULT_GAMING_FPS;
  }
  if (customFps !== undefined) {
    state.renderPrefs.customFps = clamp(Math.round(Number(customFps) || DEFAULT_CUSTOM_FPS), 5, 144);
  }
  saveRenderPrefs();
  applyRenderProfile();
}

function refreshRendererStats() {
  if (els.gamingToggle) {
    els.gamingToggle.setAttribute('aria-pressed', String(state.gamingMode));
    els.gamingToggle.textContent = `Gaming-Modus: ${state.gamingMode ? 'an' : 'aus'}`;
  }
  if (!visuals) return;
  const stats = visuals.getStats();
  if (els.vsRenderDetail) {
    els.vsRenderDetail.textContent = `Profil ${stats.profile} · Modus ${stats.mode} · Ziel ${stats.targetFps} FPS · gemessen ${stats.avgFps} FPS (Frame ${stats.avgFrameMs} ms, p95 ${stats.p95FrameMs} ms, Zeichnen ${stats.avgDrawMs} ms) · gezeichnet ${stats.drawnFrames} · Fokus ${stats.hasFocus ? 'ja' : 'nein'} (ohne Einfluss)`;
  }
  if (!els.rendererStats) return;
  const parts = [
    `Profil ${stats.profile}`,
    `Modus ${stats.mode}`,
    `Ziel ${stats.targetFps} fps`,
    `gemessen ${stats.avgFps} fps (Moment ${stats.fps})`,
    `Frame ${stats.avgFrameMs} ms (p95 ${stats.p95FrameMs} ms)`,
    `Zeichnen ${stats.avgDrawMs} ms`,
    `gezeichnet ${stats.drawnFrames}`,
    `übersprungen ${stats.skippedFrames}`,
    `Fokus ${stats.hasFocus ? 'ja' : 'nein'} (ohne Einfluss)`,
  ];
  if (stats.profile === 'gaming') parts.push(stats.gamingFps > 0 ? `Gaming ${stats.gamingFps} FPS` : 'Gaming pausiert');
  if (stats.profile === 'custom') parts.push(`Custom ${stats.customFps} FPS`);
  if (stats.engineAudio) parts.push(`Audio ${stats.audioSource}${stats.audioFresh ? ' (frisch)' : ' (kein Signal)'}`);
  if (stats.latticeState) parts.push(`Lattice ${stats.latticeState}`);
  if (stats.hidden) parts.push('pausiert (Tab verborgen/minimiert)');
  else if (!stats.visible) parts.push('pausiert (Canvas nicht sichtbar)');
  else if (stats.paused) parts.push('pausiert (Profil)');
  if (stats.reducedMotion) parts.push('reduzierte Bewegung');
  els.rendererStats.textContent = parts.join(' · ');
}

function refreshVoiceDetail() {
  if (!els.voiceDetail || !state.voiceLayer) return;
  els.voiceDetail.textContent = state.voiceLayer.list()
    .map((v) => `${v.label}: ${v.available ? 'verfügbar' : 'nicht angeschlossen'}${v.mock ? ' [MOCK]' : ''} · ${v.capabilities.join(', ')}`)
    .join(' | ');
  if (els.voiceEngineDetail) {
    const status = state.voiceEngineStatus;
    if (!state.voiceConnected || !status) {
      els.voiceEngineDetail.textContent = `Voice Engine: nicht verbunden (${state.voiceConnection})${state.voiceLastError ? ` · ${state.voiceLastError}` : ''}`;
    } else {
      const flag = (p) => `${p?.provider || '–'}${p?.mock ? ' [MOCK]' : ''}${p?.model ? ` (${p.model})` : ''}`;
      const m = status.last_metrics;
      const metrics = m
        ? ` · letzte Latenz: TTFA ${Number.isFinite(m.ttfa_ms) ? Math.round(m.ttfa_ms) + ' ms' : '–'}, STT ${Number.isFinite(m.stt_ms) ? Math.round(m.stt_ms) + ' ms' : '–'}, TTS ${Number.isFinite(m.tts_total_ms) ? Math.round(m.tts_total_ms) + ' ms' : '–'}, gesamt ${Number.isFinite(m.total_ms) ? Math.round(m.total_ms) + ' ms' : '–'}${m.interrupted ? ' · unterbrochen' : ''}${m.stt_mock || m.tts_mock || m.brain_mock ? ' · MOCK-Anteil' : ''}`
        : '';
      els.voiceEngineDetail.textContent = `Voice Engine: verbunden · Zustand ${status.state}${status.detail ? ` (${status.detail})` : ''} · Modus ${status.mode} · Eingang ${status.input?.backend || '–'} (${status.input?.source || '–'}, live=${status.input?.live === true}) · Ausgang ${status.output?.backend || '–'} (live=${status.output?.live === true}${status.output?.mock ? ', MOCK' : ''}) · VAD ${status.vad?.provider || '–'} · STT ${flag(status.stt)} · TTS ${flag(status.tts)} · Brain ${flag(status.brain)}${metrics}`;
    }
  }
  renderVoiceDevices();
}

function voiceMockLabels(status = state.voiceEngineStatus) {
  if (!status) return [];
  return ['stt', 'tts', 'brain'].filter((key) => status[key]?.mock).map((key) => `${key.toUpperCase()} MOCK`);
}

function voiceProviderLine(status = state.voiceEngineStatus) {
  if (!status) return '';
  const part = (key) => `${key.toUpperCase()} ${status[key]?.provider || '–'}${status[key]?.mock ? ' [MOCK]' : ''}`;
  return `${part('stt')} · ${part('tts')} · ${part('brain')}`;
}

function getVisualAudio() {
  if (state.voiceConnected) {
    const frame = state.voiceBridge?.latestAudioFrame?.() || null;
    const age = frame && Number.isFinite(frame.receivedAt) ? performance.now() - frame.receivedAt : null;
    return selectVisualAudio({ voiceConnected: true, frame, frameAgeMs: age, browserSample: null });
  }
  return audioEngine.sample();
}

function renderVoiceEngineSourceLabel(label) {
  if (!els.voiceEngineSource) return;
  if (!state.voiceConnected) {
    els.voiceEngineSource.textContent = state.voiceLastError
      ? `Nicht verbunden (${state.voiceConnection}): ${state.voiceLastError}`
      : 'Nicht verbunden · Browser-Sprache und Demo-Signal bleiben aktiv.';
    return;
  }
  const audioLabel = label || getVisualAudio().label || 'Voice Engine · kein Audiosignal';
  const mocks = voiceMockLabels();
  const text = `${audioLabel} · ${voiceProviderLine()}${mocks.length ? ' · MOCK aktiv' : ''}`;
  if (els.voiceEngineSource.textContent !== text) els.voiceEngineSource.textContent = text;
}

function renderVoiceDevices() {
  if (!els.voiceDeviceDetail) return;
  if (!state.voiceConnected) {
    els.voiceDeviceDetail.textContent = 'Audiogeräte: Voice Engine nicht verbunden.';
    return;
  }
  const d = state.voiceDevices;
  if (!d) {
    els.voiceDeviceDetail.textContent = 'Audiogeräte: noch nicht abgefragt (Knopf „Audiogeräte abfragen“ oder Einstellungen öffnen).';
    return;
  }
  const activeIn = d.activeInput
    ? `${d.activeInput.backend || '–'} · ${d.activeInput.device || 'Standard'} · Quelle ${d.activeInput.source || '–'} · live=${d.activeInput.live === true}`
    : '–';
  const activeOut = d.activeOutput
    ? `${d.activeOutput.backend || '–'} · ${d.activeOutput.device || 'Standard'} · live=${d.activeOutput.live === true}${d.activeOutput.mock ? ' · MOCK' : ''}`
    : '–';
  if (!d.available) {
    els.voiceDeviceDetail.textContent = `Audiogeräte nicht abfragbar (${d.error?.message || 'Backend nicht verfügbar'}) · aktiv Eingang: ${activeIn} · aktiv Ausgang: ${activeOut}`;
    return;
  }
  const fmt = (item) => (typeof item === 'string' ? item : item?.name || item?.id || JSON.stringify(item));
  const ins = (Array.isArray(d.inputs) ? d.inputs : []).map(fmt);
  const outs = (Array.isArray(d.outputs) ? d.outputs : []).map(fmt);
  els.voiceDeviceDetail.textContent = `Audio-Backend ${d.backend || '–'} · aktiv Eingang: ${activeIn} · aktiv Ausgang: ${activeOut} · Eingänge (${ins.length}): ${ins.join(', ') || '–'} · Ausgänge (${outs.length}): ${outs.join(', ') || '–'}`;
}

async function loadVoiceDevices(showToast = false) {
  if (!state.voiceBridge || !state.voiceConnected) {
    renderVoiceDevices();
    if (showToast) toast('Voice Engine ist nicht verbunden.', 2800);
    return null;
  }
  if (els.voiceDevicesRefresh) els.voiceDevicesRefresh.disabled = true;
  try {
    state.voiceDevices = await state.voiceBridge.fetchDevices();
    renderVoiceDevices();
    if (showToast) toast('Audiogeräte abgefragt.', 2200);
    return state.voiceDevices;
  } catch (err) {
    state.voiceDevices = {
      available: false,
      error: { message: err?.message || String(err) },
      inputs: [],
      outputs: [],
      activeInput: state.voiceEngineStatus?.input || null,
      activeOutput: state.voiceEngineStatus?.output || null,
    };
    renderVoiceDevices();
    if (showToast) toast(`Audiogeräte nicht abfragbar: ${err?.message || 'Fehler'}`, 3200);
    return null;
  } finally {
    if (els.voiceDevicesRefresh) els.voiceDevicesRefresh.disabled = false;
  }
}

// ------------------------------------------------------ voice settings UI
function deviceLabel(item) {
  return typeof item === 'string' ? item : item?.name || item?.id || '';
}

function fillDeviceSelect(select, items, configured, activeName) {
  if (!select) return;
  select.replaceChildren();
  const def = document.createElement('option');
  def.value = '';
  def.textContent = activeName ? `Standard / aktuell: ${activeName}` : 'Standard (Geräteerkennung)';
  select.appendChild(def);
  const names = [...new Set((Array.isArray(items) ? items : []).map(deviceLabel).filter(Boolean))];
  for (const name of names) {
    const opt = document.createElement('option');
    opt.value = name;
    opt.textContent = name;
    select.appendChild(opt);
  }
  let wanted = configured || '';
  if (wanted && !names.includes(wanted)) {
    const opt = document.createElement('option');
    opt.value = wanted;
    opt.textContent = `${wanted} (nicht erkannt)`;
    select.appendChild(opt);
  }
  select.value = names.includes(wanted) || wanted === '' ? wanted : '';
}

function parsePhrases(text) {
  return String(text || '')
    .split(/[,\n;]+/)
    .map((s) => s.trim().toLowerCase())
    .filter(Boolean);
}

function updateSettingsLabels() {
  if (els.vsTtsSpeedValue) els.vsTtsSpeedValue.textContent = `${(Number(els.vsTtsSpeed?.value) || 1).toFixed(2).replace('.', ',')}×`;
  if (els.vsVolumeValue) els.vsVolumeValue.textContent = (Number(els.vsVolume?.value) || 0).toFixed(2).replace('.', ',');
  if (els.vsWakeSensitivityValue) els.vsWakeSensitivityValue.textContent = (Number(els.vsWakeSensitivity?.value) || 0).toFixed(2).replace('.', ',');
  if (els.vsFollowupValue) els.vsFollowupValue.textContent = `${(Number(els.vsFollowup?.value) || 0).toFixed(1).replace('.', ',')} s`;
  if (els.vsVoiceIdThresholdValue) els.vsVoiceIdThresholdValue.textContent = (Number(els.vsVoiceIdThreshold?.value) || 0).toFixed(2).replace('.', ',');
  if (els.vsCustomFpsValue) els.vsCustomFpsValue.textContent = String(els.vsCustomFps?.value || 60);
}

function renderVoiceIdUI() {
  const status = state.voiceEngineStatus;
  const vi = state.voiceId || status?.voice_id || null;
  const connected = state.voiceConnected;
  const enrolling = status?.listen_mode === 'enroll';
  if (els.vsVoiceIdStatus) {
    if (!connected) els.vsVoiceIdStatus.textContent = 'Voice Engine nicht verbunden.';
    else if (!vi) els.vsVoiceIdStatus.textContent = 'Kein Voice-ID-Status verfügbar.';
    else {
      els.vsVoiceIdStatus.textContent = `Modul: ${vi.enabled ? 'aktiv' : 'aus'} · Modell: ${vi.available ? 'verfügbar' : 'fehlt'} · Profil: ${vi.enrolled ? 'eingerichtet' : 'nicht eingerichtet'} · Schwelle ${Number(vi.threshold).toFixed(2)}${vi.enrolled && vi.created_at ? ` · gelernt ${vi.created_at}` : ''}${vi.detail ? ` · ${vi.detail}` : ''}${enrolling ? ' · Aufnahme läuft – bitte sprechen' : ''}`;
    }
  }
  if (els.vsVoiceIdEnroll) {
    els.vsVoiceIdEnroll.disabled = !connected || !vi?.available || !!status?.muted || enrolling || !els.vsVoiceIdConsent?.checked;
    els.vsVoiceIdEnroll.textContent = enrolling ? 'Aufnahme läuft …' : 'Stimme einlernen (6 s)';
    els.vsVoiceIdEnroll.title = els.vsVoiceIdConsent?.checked ? 'Lokales Stimm-Embedding einlernen' : 'Zuerst die ausdrückliche Zustimmung ankreuzen';
  }
  if (els.vsVoiceIdDelete) els.vsVoiceIdDelete.disabled = !connected || !vi?.enrolled;
}

function fillVoiceProfileOptions(s, perf) {
  const profiles = Array.isArray(perf?.profiles) ? perf.profiles : [];
  if (els.vsVoiceProfile) {
    const current = s?.voice_profile || perf?.requestedProfile || 'auto';
    if (els.vsVoiceProfile.options.length <= 1 && profiles.length) {
      for (const p of profiles) {
        const opt = document.createElement('option');
        opt.value = p.id;
        opt.textContent = `${p.label}${p.available ? '' : ' (Modell fehlt)'}`;
        opt.title = `${p.description || ''} · Lizenz: ${p.license || '–'}`;
        els.vsVoiceProfile.appendChild(opt);
      }
    }
    els.vsVoiceProfile.value = [...els.vsVoiceProfile.options].some((o) => o.value === current) ? current : 'auto';
  }
  if (els.vsVoicePerformance) {
    const current = s?.performance_profile || perf?.profile || 'balanced';
    els.vsVoicePerformance.value = [...els.vsVoicePerformance.options].some((o) => o.value === current) ? current : 'balanced';
  }
  if (els.vsVoiceProfileDetail) {
    if (!state.voiceConnected) {
      els.vsVoiceProfileDetail.textContent = 'Voice Engine nicht verbunden.';
    } else if (perf) {
      const resolved = perf.resolvedVoice || {};
      const vram = perf.vram ? ` · VRAM frei ${Math.round(perf.vram.freeMb)} / ${Math.round(perf.vram.totalMb)} MB` : '';
      const fallback = perf.lastFallbackReason ? ` · Hinweis: ${perf.lastFallbackReason}` : '';
      els.vsVoiceProfileDetail.textContent = `Aktiv: ${resolved.label || perf.voiceProfile || '–'} · Engine ${perf.engine || resolved.engine || '–'} · zulässig: ${(perf.allowedEngines || []).join(', ') || '–'}${vram}${fallback}`;
    } else {
      els.vsVoiceProfileDetail.textContent = 'Stimmprofil und Performance-Profil werden von der Voice Engine automatisch auf verfügbare Modelle abgebildet (Piper bleibt Fallback).';
    }
  }
}

function populateSettingsForm() {
  const status = state.voiceEngineStatus;
  const s = state.voiceSettings || status?.settings || null;
  const connected = state.voiceConnected;
  if (els.settingsStatus) {
    els.settingsStatus.textContent = connected
      ? 'Einstellungen werden lokal in voice-settings.json neben der Voice-Engine-Konfiguration gespeichert. Gerätewechsel wirken nach einem Neustart der Voice Engine.'
      : `Voice Engine nicht verbunden (${state.voiceConnection}) – Einstellungen sind erst nach Verbindung bearbeitbar.`;
  }
  if (els.settingsSave) els.settingsSave.disabled = !connected || !s;
  if (!s) {
    renderVoiceIdUI();
    return;
  }
  if (els.vsTtsSpeed) els.vsTtsSpeed.value = String(s.tts_speed ?? 1);
  if (els.vsVolume) els.vsVolume.value = String(s.volume ?? 1);
  if (els.vsWakeSensitivity) els.vsWakeSensitivity.value = String(s.wake_sensitivity ?? 0.55);
  if (els.vsFollowup) els.vsFollowup.value = String((s.followup_ms ?? 10000) / 1000);
  if (els.vsWakePhrases) els.vsWakePhrases.value = (Array.isArray(s.wake_phrases) ? s.wake_phrases : []).join(', ');
  if (els.vsWakeEngine) els.vsWakeEngine.value = s.wake_engine || 'hybrid';
  if (els.vsHandsFree) els.vsHandsFree.checked = !!s.hands_free;
  if (els.vsWakeWord) els.vsWakeWord.checked = !!s.wake_word;
  if (els.vsMuted) els.vsMuted.checked = !!s.muted;
  if (els.vsVoiceIdEnabled) els.vsVoiceIdEnabled.checked = !!s.voice_id_enabled;
  if (els.vsVoiceIdThreshold) els.vsVoiceIdThreshold.value = String(s.voice_id_threshold ?? 0.5);
  if (els.vsVoiceName) {
    els.vsVoiceName.value = `${status?.tts?.provider || 'piper-tts'} · ${status?.tts?.model || 'de_DE-thorsten-medium'}${status?.tts?.mock ? ' [MOCK]' : ''}`;
  }
  if (els.vsVoiceIdConsent) els.vsVoiceIdConsent.checked = false;
  fillVoiceProfileOptions(s, status?.performance);
  const persisted = s.persisted || {};
  fillDeviceSelect(els.vsInput, state.voiceDevices?.inputs, persisted.input_device || '', state.voiceDevices?.activeInput?.device || status?.input?.device || '');
  fillDeviceSelect(els.vsOutput, state.voiceDevices?.outputs, persisted.output_device || '', state.voiceDevices?.activeOutput?.device || status?.output?.device || '');
  if (els.settingsHint) {
    els.settingsHint.textContent = s.settings_path ? `Datei: ${s.settings_path}` : '';
  }
  applyRenderProfile();
  updateSettingsLabels();
  renderVoiceIdUI();
}

function markSettingsDirty() {
  state.settingsDirty = true;
  updateSettingsLabels();
  if (els.vsGamingFpsRow && els.vsProfile) els.vsGamingFpsRow.hidden = els.vsProfile.value !== 'gaming';
  if (els.vsCustomFpsRow && els.vsProfile) els.vsCustomFpsRow.hidden = els.vsProfile.value !== 'custom';
}

async function refreshSettingsData() {
  if (!state.voiceBridge || !state.voiceConnected) {
    populateSettingsForm();
    return;
  }
  try {
    const [settings, devices] = await Promise.allSettled([
      state.voiceBridge.fetchSettings(),
      state.voiceBridge.fetchDevices(),
    ]);
    if (devices.status === 'fulfilled' && devices.value) {
      state.voiceDevices = devices.value;
      renderVoiceDevices();
    }
    if (settings.status === 'fulfilled' && settings.value?.settings) {
      state.voiceSettings = settings.value.settings;
      if (settings.value.voiceId) state.voiceId = settings.value.voiceId;
    }
    if (els.settingsDialog?.open) {
      state.settingsDirty = false;
      populateSettingsForm();
    }
  } catch { /* Bridge meldet Fehler */ }
}

function openVoiceSettings() {
  state.settingsDirty = false;
  populateSettingsForm();
  openDialog(els.settingsDialog);
  refreshSettingsData();
}

function collectSettingsPatch() {
  const base = state.voiceSettings;
  if (!base) return {};
  const patch = {};
  const near = (a, b) => Math.abs(Number(a) - Number(b)) < 0.001;
  const speed = Number(els.vsTtsSpeed?.value);
  if (Number.isFinite(speed) && !near(speed, base.tts_speed)) patch.tts_speed = speed;
  const volume = Number(els.vsVolume?.value);
  if (Number.isFinite(volume) && !near(volume, base.volume)) patch.volume = volume;
  const sens = Number(els.vsWakeSensitivity?.value);
  if (Number.isFinite(sens) && !near(sens, base.wake_sensitivity)) patch.wake_sensitivity = sens;
  const followup = Math.round(Number(els.vsFollowup?.value) * 1000);
  if (Number.isFinite(followup) && followup !== base.followup_ms) patch.followup_ms = followup;
  const phrases = parsePhrases(els.vsWakePhrases?.value);
  if (phrases.length && phrases.join('|') !== (base.wake_phrases || []).join('|')) patch.wake_phrases = phrases;
  if (els.vsWakeEngine && els.vsWakeEngine.value !== base.wake_engine) patch.wake_engine = els.vsWakeEngine.value;
  if (els.vsVoiceProfile && els.vsVoiceProfile.value !== (base.voice_profile || 'auto')) patch.voice_profile = els.vsVoiceProfile.value;
  if (els.vsVoicePerformance && els.vsVoicePerformance.value !== (base.performance_profile || 'balanced')) patch.performance_profile = els.vsVoicePerformance.value;
  if (els.vsHandsFree && els.vsHandsFree.checked !== !!base.hands_free) patch.hands_free = els.vsHandsFree.checked;
  if (els.vsWakeWord && els.vsWakeWord.checked !== !!base.wake_word) patch.wake_word = els.vsWakeWord.checked;
  if (els.vsMuted && els.vsMuted.checked !== !!base.muted) patch.muted = els.vsMuted.checked;
  if (els.vsVoiceIdEnabled && els.vsVoiceIdEnabled.checked !== !!base.voice_id_enabled) patch.voice_id_enabled = els.vsVoiceIdEnabled.checked;
  const thr = Number(els.vsVoiceIdThreshold?.value);
  if (Number.isFinite(thr) && !near(thr, base.voice_id_threshold)) patch.voice_id_threshold = thr;
  const persisted = base.persisted || {};
  if (els.vsInput && (els.vsInput.value || '') !== (persisted.input_device || '')) patch.input_device = els.vsInput.value || '';
  if (els.vsOutput && (els.vsOutput.value || '') !== (persisted.output_device || '')) patch.output_device = els.vsOutput.value || '';
  return patch;
}

async function saveVoiceSettings(event) {
  if (event) event.preventDefault();
  if (!state.voiceConnected || state.voiceSettingsBusy) return;
  const patch = collectSettingsPatch();
  const phrases = parsePhrases(els.vsWakePhrases?.value);
  if (!phrases.length) {
    toast('Mindestens eine Aktivierungsphrase angeben.', 3000);
    return;
  }
  // Render profile is stored in the browser (localStorage) and applied live.
  if (els.vsProfile) state.renderPrefs.profile = normalizeRenderProfile(els.vsProfile.value);
  if (els.vsGamingFps) state.renderPrefs.gamingFps = [0, 15, 24, 30].includes(Number(els.vsGamingFps.value)) ? Number(els.vsGamingFps.value) : DEFAULT_GAMING_FPS;
  if (els.vsCustomFps) state.renderPrefs.customFps = clamp(Math.round(Number(els.vsCustomFps.value) || DEFAULT_CUSTOM_FPS), 5, 144);
  saveRenderPrefs();
  applyRenderProfile();
  if (!Object.keys(patch).length) {
    state.settingsDirty = false;
    closeDialog(els.settingsDialog);
    toast('Keine Änderungen an der Voice Engine.', 2200);
    return;
  }
  state.voiceSettingsBusy = true;
  if (els.settingsSave) els.settingsSave.disabled = true;
  try {
    const ack = await state.voiceBridge.updateSettings(patch);
    if (ack?.status) applyVoiceSnapshot(ack.status);
    if (ack?.settings) state.voiceSettings = ack.settings;
    state.settingsDirty = false;
    closeDialog(els.settingsDialog);
    toast(ack?.restartRequired
      ? 'Gespeichert. Gerätewechsel wird nach Neustart der Voice Engine wirksam.'
      : 'Einstellungen gespeichert.', 3200);
  } catch {
    populateSettingsForm();
  } finally {
    state.voiceSettingsBusy = false;
    if (els.settingsSave) els.settingsSave.disabled = !state.voiceConnected;
  }
}

async function enrollVoiceIdFromUI() {
  if (!state.voiceBridge || !state.voiceConnected) return;
  if (!els.vsVoiceIdConsent?.checked) {
    toast('Bitte zuerst die ausdrückliche Zustimmung zur lokalen Speicherung des Stimm-Embeddings ankreuzen.', 3600);
    return;
  }
  const ok = window.confirm('Stimmprofil jetzt einlernen?\n\nSprich nach dem Start etwa 6 Sekunden frei und deutlich. Es wird nur das Stimm-Embedding lokal gespeichert, keine Audioaufnahme. Voice-ID ist nur ein Komfortmerkmal und keine Sicherheitsauthentifizierung.');
  if (!ok) return;
  try {
    if (typeof state.voiceBridge.enrollVoiceIdConsent === 'function') {
      await state.voiceBridge.enrollVoiceIdConsent(6000, true);
    } else {
      await state.voiceBridge.enrollVoiceId(6000);
    }
    toast('Voice-ID: Aufnahme läuft – bitte 6 Sekunden frei sprechen.', 3600);
  } catch { /* Bridge meldet Fehler */ }
}

async function deleteVoiceIdFromUI() {
  if (!state.voiceBridge || !state.voiceConnected) return;
  const ok = window.confirm('Stimmprofil wirklich löschen? Die lokale Profildatei wird entfernt.');
  if (!ok) return;
  try {
    await state.voiceBridge.deleteVoiceId();
    toast('Stimmprofil gelöscht.', 2600);
  } catch { /* Bridge meldet Fehler */ }
}

function setVoiceMuted(next) {
  if (!state.voiceConnected) return;
  const promise = state.voiceBridge?.setMuted(!!next);
  if (promise && typeof promise.then === 'function') {
    promise.catch(() => { /* Bridge meldet Fehler bereits per Toast */ });
  }
}

function renderVoiceEngineUI() {
  const connected = state.voiceConnected;
  const status = state.voiceEngineStatus;
  const muted = !!status?.muted;
  if (els.voiceEngine) els.voiceEngine.dataset.connected = String(connected);
  if (els.voiceEngineState) {
    if (connected) {
      const meta = VOICE_STATE_META[state.voiceEngineState] || VOICE_STATE_META.idle;
      els.voiceEngineState.textContent = `${meta.code}${status?.detail ? ` · ${status.detail}` : ''}`;
    } else if (state.voiceConnection === 'connecting') {
      els.voiceEngineState.textContent = 'verbinde …';
    } else {
      els.voiceEngineState.textContent = state.voiceLastError ? `nicht verbunden · ${state.voiceLastError}` : 'nicht verbunden';
    }
  }
  for (const btn of [els.veInterrupt, els.veListen, els.veWake, els.veMode, els.veMute]) {
    if (btn) btn.disabled = !connected;
  }
  if (els.vePtt) els.vePtt.disabled = !connected || muted;
  if (els.veMode && connected && status?.mode) els.veMode.value = status.mode;
  if (els.veMute) {
    els.veMute.setAttribute('aria-pressed', String(muted));
    els.veMute.classList.toggle('is-active', muted);
    els.veMute.textContent = muted ? 'Mute an' : 'Mute';
    els.veMute.title = muted ? 'Mikrofon stummgeschaltet – klicken zum Aktivieren' : 'Mikrofon vollständig stummschalten';
  }
  if (els.vePtt) els.vePtt.title = muted ? 'Mikrofon ist stummgeschaltet' : 'Push-to-Talk: gedrückt halten und sprechen';
  if (els.veListen) {
    els.veListen.setAttribute('aria-pressed', String(!!status?.hands_free));
    els.veListen.title = 'Freihändiger Modus: VAD-gesteuerte Sprachaufnahme ohne Tastendruck';
  }
  if (els.veWake) {
    els.veWake.setAttribute('aria-pressed', String(!!status?.wake_word));
    const wake = status?.wake;
    els.veWake.title = wake
      ? `Wake-Word „${status?.settings?.wake_phrases?.[0] || 'hey jarvis'}“ (${wake.active || wake.engine}${wake.available ? '' : ', Modell fehlt – STT-Fallback'})`
      : 'Wake-Word-Modus (lokal)';
  }
  if (els.vePtt) {
    const held = !!status?.ptt_down || voicePttHeld;
    els.vePtt.setAttribute('aria-pressed', String(held));
    els.vePtt.classList.toggle('is-holding', held);
  }
  if (state.settingsDirty && els.settingsDialog?.open) {
    // Unsaved edits win over live state updates.
  } else if (els.settingsDialog?.open || !state.voiceSettings) {
    // keep dialog fresh only when open and untouched (handled in snapshot below)
  }
  renderVoiceEngineSourceLabel();
  renderVoiceIdUI();
}

function applyVoiceSnapshot(status) {
  if (!status || typeof status !== 'object') return;
  state.voiceEngineStatus = status;
  state.voiceEngineState = normalizeVoiceState(status.state);
  noteVoiceEngineStateForVisuals(state.voiceEngineState);
  state.voiceConnected = true;
  if (status.settings) state.voiceSettings = status.settings;
  if (status.voice_id) state.voiceId = status.voice_id;
  state.voiceLayer?.setVoiceEngine({
    connected: true,
    mock: voiceMockLabels(status).length > 0,
    state: state.voiceEngineState,
  });
  renderDisplayState();
  renderVoiceEngineUI();
  syncGamingMode();
  refreshVoiceDetail();
  if (els.settingsDialog?.open && !state.settingsDirty) populateSettingsForm();
}

function handleVoiceConnection(info) {
  if (!info) return;
  const wasConnected = state.voiceConnected;
  state.voiceConnection = info.connection || 'disconnected';
  state.voiceConnected = info.connected === true;
  state.voiceHealth = info.health || state.voiceHealth;
  state.voiceLastError = info.error || null;
  if (state.voiceConnected) {
    if (info.status) {
      applyVoiceSnapshot(info.status);
    } else {
      noteVoiceEngineStateForVisuals(state.voiceEngineState);
      state.voiceLayer?.setVoiceEngine({ connected: true, mock: false, state: state.voiceEngineState });
      renderDisplayState();
      renderVoiceEngineUI();
      syncGamingMode();
      refreshVoiceDetail();
    }
    const provider = state.voiceEngineStatus ? ` · ${voiceProviderLine()}` : '';
    setComponent('voice', { connection: 'connected', detail: `Voice Engine · ${state.voiceEngineState}${provider}` });
    return;
  }
  if (wasConnected) {
    state.voiceDevices = null;
    state.voiceSettings = null;
    state.voiceId = null;
  }
  state.voiceEngineState = 'idle';
  clearInterruptedVisualHold();
  voicePttHeld = false;
  state.voiceLayer?.setVoiceEngine({ connected: false, mock: false });
  setComponent('voice', {
    connection: 'disconnected',
    detail: state.voiceLastError ? `Voice Engine nicht verbunden: ${state.voiceLastError}` : 'Voice Engine nicht verbunden',
  });
  renderDisplayState();
  renderVoiceEngineUI();
  syncGamingMode();
  refreshVoiceDetail();
}

function handleVoiceEvent(ev) {
  if (!ev || typeof ev !== 'object') return;
  const data = ev.data && typeof ev.data === 'object' ? ev.data : {};
  if (ev.type === 'voice.stt' && data.phase === 'final' && typeof data.text === 'string' && data.text.trim()) {
    const turnId = data.turnId || null;
    if (!voiceTurnView || voiceTurnView.turnId !== turnId) {
      voiceTurnView = { turnId, userShown: false, msg: null, span: null, tag: null, text: '' };
    }
    if (!voiceTurnView.userShown) {
      voiceTurnView.userShown = true;
      const meta = ['SPRACHEINGABE', data.provider, data.model, data.mock ? 'MOCK' : null].filter(Boolean).join(' · ');
      addMessage('user', data.text.trim(), meta);
    }
    return;
  }
  if (ev.type === 'voice.brain' && data.phase === 'done' && data.turnId && data.turnId === voiceTurnView?.turnId) {
    const display = data.meta?.displayText;
    if (typeof display === 'string' && display.trim() && display.length <= 8192) {
      voiceTurnView.display = display;
      if (voiceTurnView.msg) {
        voiceTurnView.msg.text = display;
        voiceTurnView.span.textContent = display;
      }
    }
    return;
  }
  if (ev.type === 'voice.tts' && data.phase === 'segment' && typeof data.text === 'string' && data.text.trim()) {
    if (!voiceTurnView || (data.turnId && voiceTurnView.turnId !== data.turnId)) {
      voiceTurnView = { turnId: data.turnId || null, userShown: false, msg: null, span: null, tag: null, text: '' };
    }
    if (!voiceTurnView.msg) {
      const created = beginAssistantMessage('JARVIS · Sprache');
      voiceTurnView.msg = created.msg;
      voiceTurnView.span = created.span;
      voiceTurnView.tag = created.tag;
    }
    const piece = data.text.trim();
    voiceTurnView.text = voiceTurnView.text ? `${voiceTurnView.text} ${piece}` : piece;
    voiceTurnView.msg.text = voiceTurnView.display || voiceTurnView.text;
    voiceTurnView.span.textContent = voiceTurnView.msg.text;
    if (voiceTurnView.tag) {
      const isClarify = state.lastClarifyTurnId && state.lastClarifyTurnId === (data.turnId || voiceTurnView.turnId);
      voiceTurnView.tag.textContent = isClarify
        ? `JARVIS · Rückfrage${data.mock ? ' [MOCK]' : ''}${data.provider ? ` · ${data.provider}` : ''}`
        : `JARVIS · Sprache${data.mock ? ' [MOCK]' : ''}${data.provider ? ` · ${data.provider}` : ''}`;
    }
    els.chat.scrollTop = els.chat.scrollHeight;
    return;
  }
  if (ev.type === 'voice.turn' && data.phase === 'cancelled') {
    if (!voiceTurnView || (data.turnId && voiceTurnView.turnId && data.turnId !== voiceTurnView.turnId)) {
      voiceTurnView = { turnId: data.turnId || null, userShown: false, msg: null, span: null, tag: null, text: '' };
    }
    if (!voiceTurnView.msg) {
      const created = beginAssistantMessage('JARVIS · Sprache · unterbrochen');
      voiceTurnView.msg = created.msg;
      voiceTurnView.span = created.span;
      voiceTurnView.tag = created.tag;
      voiceTurnView.text = 'Antwort unterbrochen.';
      created.msg.text = voiceTurnView.text;
      created.span.textContent = voiceTurnView.text;
    } else if (!voiceTurnView.text) {
      voiceTurnView.text = 'Antwort abgebrochen.';
      voiceTurnView.msg.text = voiceTurnView.text;
      voiceTurnView.span.textContent = voiceTurnView.text;
    }
    if (voiceTurnView.tag) voiceTurnView.tag.textContent = 'JARVIS · Sprache · unterbrochen';
    els.chat.scrollTop = els.chat.scrollHeight;
    return;
  }
  if (ev.type === 'voice.clarify' && data.phase === 'clarify') {
    state.lastClarifyTurnId = data.turnId || null;
    state.lastClarifyQuestion = data.question || '';
    return;
  }
  if (ev.type === 'voice.barge_in' && data.phase === 'detected') {
    const ms = Number.isFinite(Number(data.latencyMs)) ? ` nach ${Math.round(Number(data.latencyMs))} ms` : '';
    toast(`Unterbrechung erkannt${ms}.`, 2600);
    return;
  }
  if (ev.type === 'voice.wake' && data.matched === true) {
    const detail = data.engine === 'openwakeword' && Number.isFinite(Number(data.score))
      ? ` (${Number(data.score).toFixed(2)} ≥ ${Number(data.threshold).toFixed(2)})`
      : '';
    toast(`Wake-Word erkannt · ${data.engine || 'lokal'}${detail}`, 2400);
    return;
  }
  if (ev.type === 'voice.voiceid') {
    if (data.action === 'enroll' || data.action === 'delete') {
      if (String(data.phase || '').endsWith('_ok')) {
        if (data.status) {
          state.voiceId = data.status;
          if (state.voiceEngineStatus) state.voiceEngineStatus = { ...state.voiceEngineStatus, voice_id: data.status };
        }
        toast(data.action === 'enroll' ? 'Stimmprofil gespeichert (nur Embedding, kein Audio).' : 'Stimmprofil gelöscht.', 3000);
      } else if (String(data.phase || '').endsWith('_error')) {
        toast(`Voice-ID: ${data.message || data.code || 'Fehler'}`, 3600);
      }
      renderVoiceIdUI();
      if (els.settingsDialog?.open && !state.settingsDirty) populateSettingsForm();
    }
    return;
  }
  if (ev.type === 'voice.turn' && data.phase === 'final') {
    if (voiceTurnView?.msg && data.outcome === 'clarify') {
      if (voiceTurnView.tag) voiceTurnView.tag.textContent = 'JARVIS · Rückfrage (ohne Brain)';
    } else if (data.outcome === 'stopped') {
      if (voiceTurnView?.msg) {
        if (voiceTurnView.tag) voiceTurnView.tag.textContent = 'JARVIS · gestoppt';
      } else {
        addMessage('assistant', 'Gestoppt.', 'Sprachbefehl');
      }
    } else if (data.outcome === 'rejected') {
      addMessage('assistant', 'Stimme nicht erkannt – Anfrage ignoriert.', 'VOICE-ID');
    } else if (data.outcome === 'error' && voiceTurnView?.msg) {
      if (voiceTurnView.tag) voiceTurnView.tag.textContent = `JARVIS · Sprache · Fehler${data.code ? ` ${data.code}` : ''}`;
    }
  }
}

function initVoiceEngine() {
  if (state.voiceBridge) return;
  state.voiceBridge = createVoiceBridge({
    getRawConfig: () => {
      const cfg = window.__FERRUM_CONFIG__;
      if (cfg && (cfg.voiceToken || cfg.voiceUrl)) return cfg;
      if (state.gatewayConfig?.voiceToken && state.gatewayConfig?.voiceUrl) {
        return { voiceUrl: state.gatewayConfig.voiceUrl, voiceToken: state.gatewayConfig.voiceToken };
      }
      return cfg || null;
    },
    onEvent: (ev) => { handleVoiceEvent(ev); },
    onConnection: (info) => { handleVoiceConnection(info); },
    onSnapshot: (status) => { applyVoiceSnapshot(status); },
    onState: (name, data, status) => {
      state.voiceEngineState = normalizeVoiceState(name);
      noteVoiceEngineStateForVisuals(state.voiceEngineState);
      if (status) state.voiceEngineStatus = status;
      state.voiceConnected = true;
      state.voiceLayer?.setVoiceEngine({
        connected: true,
        mock: voiceMockLabels(state.voiceEngineStatus).length > 0,
        state: state.voiceEngineState,
      });
      renderDisplayState();
      renderVoiceEngineUI();
      syncGamingMode();
      refreshVoiceDetail();
      visuals?.wake?.();
    },
    onAudio: () => { visuals?.wake?.(); },
    onMetrics: (metrics) => {
      if (state.voiceEngineStatus) state.voiceEngineStatus = { ...state.voiceEngineStatus, last_metrics: metrics };
      if (!els.diagnosticsDialog?.hidden) refreshVoiceDetail();
    },
    onError: (data) => {
      const nowMs = performance.now();
      if (nowMs - state.voiceLastErrorToastAt < 1800) return;
      state.voiceLastErrorToastAt = nowMs;
      const prefix = data?.source === 'engine' ? 'Voice Engine' : 'Voice-Engine-Befehl';
      toast(`${prefix}: ${data?.message || data?.code || 'Fehler'}`, 3600);
    },
  });
  state.voiceBridge.start();
  renderVoiceEngineUI();
  refreshVoiceDetail();
}

function formatJarvisReading(key, entry) {
  if (!entry || typeof entry !== 'object') return { text: 'nicht verfügbar', state: 'missing' };
  const state = entry.state || 'missing';
  const value = Number(entry.value);
  if (state === 'fresh' && entry.value !== null && Number.isFinite(value)) {
    const unit = entry.unit || '';
    let shown;
    if (unit === 'B') shown = `${(value / 1073741824).toLocaleString('de-DE', { minimumFractionDigits: 2, maximumFractionDigits: 2 })} GiB`;
    else if (unit === 'C') shown = `${value.toLocaleString('de-DE', { maximumFractionDigits: 1 })} °C`;
    else if (unit === '%') shown = `${value.toLocaleString('de-DE', { minimumFractionDigits: 1, maximumFractionDigits: 1 })} %`;
    else shown = `${value.toLocaleString('de-DE', { maximumFractionDigits: 2 })}${unit ? ` ${unit}` : ''}`;
    const age = Number.isFinite(Number(entry.ageMs)) ? ` · ${Math.round(Number(entry.ageMs))} ms` : '';
    return { text: `${shown}${age}`, state: 'fresh' };
  }
  if (state === 'stale') {
    const age = Number.isFinite(Number(entry.ageMs)) ? ` (Alter ${Math.round(Number(entry.ageMs))} ms)` : '';
    return { text: `nicht verfügbar – veraltet${age}`, state: 'stale' };
  }
  if (state === 'invalid') return { text: 'ungültig', state: 'invalid' };
  return { text: 'nicht verfügbar', state: 'missing' };
}

function renderJarvisTelemetry() {
  if (els.jarvisTelemetryMeta) els.jarvisTelemetryMeta.textContent = 'nicht verbunden';
  if (els.jarvisTelemetrySummary) els.jarvisTelemetrySummary.textContent = 'JARVIS nicht verbunden – keine Hardwarewerte über JARVIS verfügbar.';
  if (els.jarvisTelemetryList) els.jarvisTelemetryList.replaceChildren();
  if (!els.jarvisTelemetryList) return;
  if (!state.jarvisConnected) return;
  if (els.jarvisTelemetryMeta) els.jarvisTelemetryMeta.textContent = 'JARVIS';
  if (state.jarvisTelemetryError) {
    if (els.jarvisTelemetrySummary) els.jarvisTelemetrySummary.textContent = `JARVIS-Telemetrie nicht verfügbar: ${state.jarvisTelemetryError}`;
    return;
  }
  const snap = state.jarvisTelemetry;
  if (!snap) {
    if (els.jarvisTelemetrySummary) els.jarvisTelemetrySummary.textContent = 'Noch keine JARVIS-Telemetrie geladen.';
    return;
  }
  const readings = snap.readings && typeof snap.readings === 'object' ? snap.readings : {};
  const keys = [...new Set([...JARVIS_FIELD_ORDER, ...Object.keys(readings)])];
  for (const key of keys) {
    const fmt = formatJarvisReading(key, readings[key] || { state: 'missing' });
    const row = document.createElement('div');
    row.className = 'hardware-row';
    const name = document.createElement('span');
    name.className = 'hardware-name';
    name.textContent = JARVIS_FIELD_LABELS[key] || key;
    const value = document.createElement('span');
    value.className = 'hardware-value';
    value.dataset.state = fmt.state;
    value.textContent = fmt.text;
    row.append(name, value);
    els.jarvisTelemetryList.appendChild(row);
  }
  const av = snap.availability || {};
  const src = snap.detail?.source || {};
  const parts = [];
  if (src.source) parts.push(src.source);
  if (src.trust) parts.push(src.trust);
  if (src.profile || snap.detail?.profile) parts.push(`Profil ${src.profile || snap.detail?.profile}`);
  if (src.cached) parts.push('aus Cache');
  if (typeof src.readUs === 'number') parts.push(`Bridge ${Math.round(src.readUs / 1000)} ms`);
  if (!snap.live) parts.push('nicht live (keine frischen J04SIG2-Werte)');
  els.jarvisTelemetryMeta.textContent = parts.join(' · ') || 'JARVIS';
  els.jarvisTelemetrySummary.textContent = `${av.fresh ?? 0} aktuell · ${av.stale ?? 0} veraltet · ${av.invalid ?? 0} ungültig · ${av.missing ?? 0} nicht verfügbar`;
}

async function loadJarvisTelemetry({ silent = false, auto = false } = {}) {
  if (auto && state.jarvisTelemetryBusy) return { ok: false, busy: true };
  if (!state.gatewayClient || !state.jarvisConnected || !state.jarvisAdapter) {
    state.jarvisTelemetry = null;
    state.jarvisTelemetryError = state.jarvisConnected ? 'Gateway nicht verbunden.' : 'JARVIS nicht verbunden.';
    renderJarvisTelemetry();
    return { ok: false, error: state.jarvisTelemetryError };
  }
  state.jarvisTelemetryBusy = true;
  if (!auto) {
    if (els.jarvisTelemetryRefresh) els.jarvisTelemetryRefresh.disabled = true;
    if (els.jarvisTelemetrySummary) els.jarvisTelemetrySummary.textContent = 'JARVIS-Telemetrie wird abgerufen …';
  }
  try {
    const env = await state.jarvisAdapter.telemetry();
    const check = validateEnvelope(env);
    if (!check.ok || env.type !== 'telemetry.snapshot') {
      throw new Error(check.ok ? 'Ungültige Telemetrie-Antwort' : `${check.code}: ${check.error}`);
    }
    state.jarvisTelemetry = { ...env.data, receivedAt: Date.now() };
    state.jarvisTelemetryError = null;
    const liveIngest = env.data.live === true ? ingestLiveTelemetry(env.data) : null;
    renderJarvisTelemetry();
    return { ok: true, availability: env.data.availability || null, live: env.data.live === true, liveIngest };
  } catch (err) {
    state.jarvisTelemetry = null;
    state.jarvisTelemetryError = err?.message || 'Telemetrie nicht verfügbar';
    renderJarvisTelemetry();
    if (!silent) toast(`JARVIS-Telemetrie nicht verfügbar: ${state.jarvisTelemetryError}`, 3800);
    return { ok: false, error: state.jarvisTelemetryError };
  } finally {
    state.jarvisTelemetryBusy = false;
    if (!auto && els.jarvisTelemetryRefresh) els.jarvisTelemetryRefresh.disabled = false;
  }
}

function scheduleLiveTelemetry(delay = 1500) {
  clearTimeout(liveTelemetryTimer);
  liveTelemetryTimer = setTimeout(async () => {
    liveTelemetryTimer = null;
    if (document.hidden) {
      scheduleLiveTelemetry(1500);
      return;
    }
    if (state.gatewayClient && !state.gatewayManualPaused && state.jarvisConnected && state.jarvisAdapter) {
      await loadJarvisTelemetry({ silent: true, auto: true });
    }
    scheduleLiveTelemetry(1500);
  }, delay);
}

function renderJarvisRoutingDiagnostics() {
  if (!els.jarvisRoutingList) return;
  els.jarvisRoutingList.replaceChildren();
  const diag = state.jarvisRoutingDiagnostics;
  if (!state.jarvisConnected || !diag) {
    if (els.jarvisRoutingMeta) els.jarvisRoutingMeta.textContent = state.jarvisConnected ? 'keine Daten' : 'nicht verbunden';
    if (els.jarvisRoutingSummary) {
      els.jarvisRoutingSummary.textContent = state.jarvisConnected
        ? 'Noch keine Routing-Entscheidungen erfasst.'
        : 'JARVIS nicht verbunden – keine Routing-Diagnose verfügbar.';
    }
    return;
  }
  const r = diag.routing || {};
  const gpu = diag.gpu || {};
  const ram = typeof diag.availableRamMb === 'number' ? `${(diag.availableRamMb / 1024).toFixed(1).replace('.', ',')} GiB RAM frei` : null;
  const vram = typeof gpu.vramFreeMb === 'number' && typeof gpu.vramTotalMb === 'number'
    ? `VRAM ${(gpu.vramFreeMb / 1024).toFixed(1).replace('.', ',')} / ${(gpu.vramTotalMb / 1024).toFixed(1).replace('.', ',')} GiB frei`
    : null;
  const gpuLabel = gpu.enabled
    ? `GPU ${gpu.model || 'CUDA'} (${gpu.warm ? 'warm' : 'kalt'})`
    : (diag.warmLocal ? 'CPU warm' : 'CPU-Fallback');
  if (els.jarvisModel && Array.isArray(gpu.installedModels) && gpu.installedModels.length > 0) {
    const current = gpu.enabled ? gpu.model : 'cpu';
    els.jarvisModel.replaceChildren();
    for (const m of gpu.installedModels) {
      const opt = document.createElement('option');
      opt.value = m;
      opt.textContent = `${m} (GPU · CUDA)`;
      els.jarvisModel.appendChild(opt);
    }
    const cpuOpt = document.createElement('option');
    cpuOpt.value = 'cpu';
    cpuOpt.textContent = 'Qwen3.5-4B (CPU-Fallback)';
    els.jarvisModel.appendChild(cpuOpt);
    if (current && [...els.jarvisModel.options].some((o) => o.value === current)) {
      els.jarvisModel.value = current;
    }
  }
  if (els.jarvisRoutingMeta) {
    els.jarvisRoutingMeta.textContent = [diag.mode, diag.policy, gpuLabel, vram, ram].filter(Boolean).join(' · ');
  }
  if (els.jarvisRoutingSummary) {
    const projCount = typeof diag.projectCount === 'number' ? ` · ${diag.projectCount} Projekte` : '';
    els.jarvisRoutingSummary.textContent = `${r.totalTurns ?? 0} Züge · ${r.fallbackCount ?? 0} Fallbacks · ${r.errorCount ?? 0} Fehler${projCount}`;
  }
  const recent = Array.isArray(r.recent) ? r.recent.slice(0, 6) : [];
  for (const item of recent) {
    const row = document.createElement('div');
    row.className = 'hardware-row';
    const left = document.createElement('span');
    left.className = 'hardware-name';
    const taskTag = item.taskKind ? ` [${item.taskKind}]` : '';
    left.textContent = `${item.pathLabel || item.path || '–'}${taskTag}${item.fallbackUsed ? ' (Fallback)' : ''}`;
    const right = document.createElement('span');
    right.className = 'hardware-value';
    const ms = typeof item.latencyMs === 'number' ? `${item.latencyMs} ms` : '–';
    const tps = typeof item.tokensPerSec === 'number' ? `${item.tokensPerSec.toFixed(1)} tok/s` : null;
    const parts = [ms, tps, item.model || item.provider, item.reason].filter(Boolean);
    right.textContent = parts.join(' · ');
    row.append(left, right);
    els.jarvisRoutingList.appendChild(row);
  }
}

async function loadJarvisRoutingDiagnostics() {
  if (!state.gatewayClient || !state.jarvisConnected || !state.jarvisAdapter?.diagnostics) {
    state.jarvisRoutingDiagnostics = null;
    renderJarvisRoutingDiagnostics();
    return null;
  }
  try {
    const env = await state.jarvisAdapter.diagnostics();
    if (validateEnvelope(env).ok && env.type === 'diagnostics') {
      state.jarvisRoutingDiagnostics = env.data;
    }
  } catch {
    state.jarvisRoutingDiagnostics = null;
  }
  renderJarvisRoutingDiagnostics();
  return state.jarvisRoutingDiagnostics;
}

async function refreshDiagnostics() {
  if (state.gatewayClient && !state.gatewayManualPaused) {
    await checkGateway();
    scheduleGatewayCheck();
  }
  await loadJarvisRoutingDiagnostics();
  renderComponents();
  renderCapabilities();
  refreshVoiceDetail();
  refreshRendererStats();
  renderJarvisTelemetry();
  renderJarvisRoutingDiagnostics();
  if (els.diagnosticsContract) {
    els.diagnosticsContract.textContent = `Vertrag ${PROTO} · Release ${CONTRACT_RELEASE} · UI E03A · Selbsttest 8 Prüfungen`;
  }
  if (els.telemetrySourceDetail) {
    const live = state.telemetryLive?.snapshot;
    els.telemetrySourceDetail.textContent = live
      ? `Live · ${live.source} · trust=${live.trust} · seq=${live.seq} · Schema ${live.schema}`
      : 'Demo · synthetisch · ferrum-core-demo (keine echten Systemwerte) · Vertrag bereit für J04SIG2-Live-Snapshots';
  }
}

function setBrainPreference(value) {
  if (!['auto', 'jarvis', 'gateway', 'demo'].includes(value)) return;
  if (state.pendingApproval) { toast('Bitte erst die Demo-Freigabe abschließen.'); updateBrainLabel(); return; }
  if (state.brainPreference !== value) {
    stopBrain();
    state.gatewayHistory = [];
    state.turnSeq++;
    setState('idle');
  }
  state.brainPreference = value;
  if (els.brainSelect) els.brainSelect.value = value;
  updateBrainLabel();
  const label = value === 'demo' ? 'nur Demo-Brain'
    : value === 'jarvis' ? 'JARVIS ohne Fallback'
      : value === 'gateway' ? 'Gateway-Modell bevorzugt'
        : 'automatisch (JARVIS, sonst Gateway)';
  toast(`Freie Fragen: ${label}`);
}

async function applyJarvisMode() {
  if (!state.jarvisConnected || !state.jarvisAdapter) return;
  const mode = els.jarvisMode.value;
  stopBrain();
  try {
    const env = await state.jarvisAdapter.setMode(mode);
    if (validateEnvelope(env).ok && env.type === 'component.status') {
      state.jarvisStatus = { ...env.data, contractId: env.id };
      updateJarvisUI(env.data);
      syncGamingMode();
      updateBrainLabel();
      toast(`JARVIS-Modus: ${env.data.fields?.mode || mode}`);
    } else {
      toast('JARVIS-Modus konnte nicht gesetzt werden.');
    }
  } catch (err) {
    toast(`JARVIS-Modus: ${err.message}`, 3600);
  }
}

async function applyJarvisModel() {
  if (!state.jarvisConnected || !state.jarvisAdapter?.setModel || !els.jarvisModel) return;
  const model = els.jarvisModel.value;
  stopBrain();
  try {
    const env = await state.jarvisAdapter.setModel(model);
    if (validateEnvelope(env).ok && env.type === 'component.status') {
      state.jarvisStatus = { ...env.data, contractId: env.id };
      updateJarvisUI(env.data);
      updateBrainLabel();
      await loadJarvisRoutingDiagnostics();
      toast(`JARVIS-Modell: ${env.data.fields?.gpuEnabled === false ? 'CPU-Fallback' : (env.data.fields?.gpuModel || model)}`);
    } else {
      toast('JARVIS-Modell konnte nicht gewechselt werden.');
    }
  } catch (err) {
    toast(`JARVIS-Modell: ${err.message}`, 3600);
  }
}

function nextCheckDelay() {
  if (state.gatewayStatus === 'connected') return 5000;
  return Math.min(15000, 1000 * 2 ** Math.min(4, Math.max(0, state.gatewayFailures - 1)));
}

function scheduleGatewayCheck(delay = nextCheckDelay()) {
  clearTimeout(gatewayTimer);
  gatewayTimer = null;
  if (state.gatewayManualPaused) return;
  gatewayTimer = setTimeout(async () => {
    gatewayTimer = null;
    if (document.hidden || state.gatewayManualPaused) { scheduleGatewayCheck(5000); return; }
    await checkGateway();
    scheduleGatewayCheck();
  }, Math.max(500, delay));
}

async function checkGateway() {
  if (!state.gatewayClient) {
    setGatewayStatus('demo', 'Demo-Betrieb: keine Gateway-Konfiguration. Die Oberfläche bleibt bedienbar.');
    return false;
  }
  if (state.gatewayManualPaused) return false;
  try {
    const health = await state.gatewayClient.health();
    state.gatewayFailures = 0;
    setGatewayStatus('connected', `Verbunden mit ${state.gatewayConfig.gatewayUrl} · ${health.service || 'ferrum-gateway'}`);
    await refreshGatewayInfo();
    await refreshJarvis();
    return true;
  } catch (err) {
    state.gatewayFailures += 1;
    const delay = Math.min(15000, 1000 * 2 ** Math.min(4, state.gatewayFailures - 1));
    setGatewayStatus('disconnected', `Gateway nicht erreichbar: ${err.message}. Nächster Versuch in ${Math.round(delay / 1000)} s. Die Oberfläche bleibt bedienbar; der Demo-Brain antwortet.`);
    return false;
  }
}

async function toggleConnection() {
  if (state.gatewayManualPaused) {
    state.gatewayManualPaused = false;
    state.gatewayFailures = 0;
    if (els.connToggle) els.connToggle.textContent = 'Verbindung trennen';
    setGatewayStatus('connecting', 'Verbindung wird wiederhergestellt …');
    const ok = await checkGateway();
    scheduleGatewayCheck();
    toast(ok ? 'Gateway verbunden.' : `Gateway nicht erreichbar: ${state.gatewayDetail}`, 3600);
  } else {
    stopBrain();
    state.gatewayManualPaused = true;
    clearTimeout(gatewayTimer);
    gatewayTimer = null;
    clearTimeout(jarvisTimer);
    if (els.connToggle) els.connToggle.textContent = 'Verbinden';
    state.jarvisConnected = false;
    updateJarvisUI(null);
    setGatewayStatus('disconnected', 'Verbindung manuell getrennt. Der Demo-Brain bleibt aktiv.');
    renderCapabilities();
    toast('Gateway-Verbindung getrennt (nur Oberfläche).');
  }
}

function openDiagnostics() {
  renderComponents();
  renderCapabilities();
  refreshVoiceDetail();
  renderVoiceDevices();
  refreshRendererStats();
  openDialog(els.diagnosticsDialog);
  refreshDiagnostics();
  clearInterval(diagnosticsTimer);
  diagnosticsTimer = setInterval(refreshRendererStats, 700);
}

function closeDiagnostics() {
  closeDialog(els.diagnosticsDialog);
  clearInterval(diagnosticsTimer);
  diagnosticsTimer = null;
}

async function initGateway() {
  try {
    const config = await loadGatewayConfig();
    state.gatewayConfig = config;
    if (config.brain) {
      state.brainPreference = 'jarvis';
      els.brainSelect.value = 'jarvis';
    }
    state.gatewayClient = createGatewayClient(config);
    els.gatewayUrl.textContent = config.gatewayUrl;
    els.gatewayModel.textContent = config.model;
    els.gatewayConfigPath.textContent = config.configPath;
    await checkGateway();
  } catch (err) {
    state.gatewayClient = null;
    els.gatewayUrl.textContent = 'keine Konfiguration';
    els.gatewayModel.textContent = '–';
    els.gatewayConfigPath.textContent = './config.json (nicht gefunden)';
    setGatewayStatus('demo', `Demo-Betrieb: ${err.message}. Die Oberfläche bleibt bedienbar.`);
  }
  scheduleGatewayCheck(5000);
}

function beginAssistantMessage(meta) {
  const msg = { role: 'assistant', text: '', ...(meta ? { meta } : {}) };
  state.messages.push(msg);
  const el = document.createElement('div');
  el.className = 'msg msg--assistant';
  const span = document.createElement('span');
  span.className = 'msg-text';
  el.appendChild(span);
  if (meta) {
    const tag = document.createElement('span');
    tag.className = 'msg-meta';
    tag.textContent = meta;
    el.appendChild(tag);
  }
  els.chat.appendChild(el);
  els.chat.scrollTop = els.chat.scrollHeight;
  return { msg, span, tag: el.querySelector(".msg-meta") };
}

async function runGatewayTurn(text, myTurn) {
  if (!state.gatewayClient || state.gatewayStatus !== 'connected') {
    setState('idle');
    addMessage('assistant', gatewayFallbackText());
    return;
  }
  const client = state.gatewayClient;
  abortGateway?.abort();
  const controller = new AbortController();
  abortGateway = controller;
  const timer = setTimeout(() => {
    controller.abort(new DOMException('Zeitlimit überschritten', 'TimeoutError'));
  }, client.config.requestTimeoutMs);

  setState('tool');
  addMessage('tool', `gateway.request · ${client.config.model} · streaming`);
  const messages = [
    { role: 'system', content: GATEWAY_SYSTEM },
    ...state.gatewayHistory.slice(-8),
    { role: 'user', content: text },
  ];
  const { msg, span } = beginAssistantMessage('GATEWAY');
  let firstChunk = true;
  try {
    const result = await client.stream(messages, {
      signal: controller.signal,
      onDelta: (delta, full) => {
        if (myTurn !== state.turnSeq) return;
        if (firstChunk) {
          firstChunk = false;
          setState('speaking');
        }
        msg.text = full;
        span.textContent = full;
        els.chat.scrollTop = els.chat.scrollHeight;
      },
    });
    if (myTurn !== state.turnSeq) return;
    msg.text = result.content;
    span.textContent = result.content;
    state.gatewayHistory.push({ role: 'user', content: text }, { role: 'assistant', content: result.content });
    if (state.gatewayHistory.length > 12) state.gatewayHistory = state.gatewayHistory.slice(-12);
    setState('speaking');
    if (state.ttsEnabled) {
      await speakText(result.content);
      await sleep(180);
    } else {
      await sleep(500);
    }
    if (myTurn !== state.turnSeq) return;
    setState('success');
    await sleep(700);
    if (myTurn === state.turnSeq && state.name === 'success') setState('idle');
  } catch (err) {
    if (myTurn !== state.turnSeq) return;
    const reason = err?.name === 'AbortError'
      ? 'Abbruch durch den Nutzer'
      : err?.name === 'TimeoutError'
        ? 'Zeitlimit überschritten'
        : (err?.message || 'Netzwerkfehler');
    if (err?.name !== 'AbortError') {
      setGatewayStatus('disconnected', `Gateway-Fehler: ${reason}. Die Oberfläche bleibt bedienbar; der Demo-Brain antwortet.`);
    }
    const suffix = `\n\n[Gateway: ${reason}. ${gatewayFallbackText()}]`;
    msg.text = msg.text ? `${msg.text}${suffix}` : `Gateway-Aufruf fehlgeschlagen: ${reason}. ${gatewayFallbackText()}`;
    span.textContent = msg.text;
    setState('error');
    await sleep(1200);
    if (myTurn === state.turnSeq) setState('idle');
  } finally {
    clearTimeout(timer);
    if (abortGateway === controller) {
      abortGateway = null;
      $('#brain-stop').hidden = true;
    }
  }
}

async function runJarvisTurn(text, myTurn, adapter, source) {
  abortGateway?.abort();
  const controller = new AbortController();
  abortGateway = controller;
  const requestId = makeTurnId('turn');
  setState('thinking');
  const { msg, span, tag } = beginAssistantMessage('JARVIS · wartet …');
  state.activeJarvisTurn = { id: requestId, controller, msg, span, tag };
  $('#brain-stop').hidden = false;
  publishBrain('start');
  let full = '';
  let firstDelta = true;
  let streamError = null;
  let doneMeta = null;
  let speech = '';
  try {
    await adapter.ask(text, {
      signal: controller.signal,
      requestId, voice:source === 'voice',
      onEvent: (env) => {
        if (myTurn !== state.turnSeq) return;
        if (env.type === 'assistant.state') {
          if (env.data.turn) state.activeJarvisTurn.turn = env.data.turn;
          if (env.data.provider) tag.textContent = [env.data.provider, env.data.model].filter(Boolean).join(' · ');
          if (env.data.state === 'thinking') publishBrain('provider', { warm: env.data.warm, historyPairs: env.data.historyPairs });
          if (env.data.state === 'thinking') setState('thinking');
          else if (env.data.state === 'speaking') setState('speaking');
        } else if (env.type === 'assistant.delta') {
          if (firstDelta) {
            firstDelta = false;
            setState('speaking');
          }
          full += env.data.text || '';
          publishBrain('delta', { text: env.data.text });
          msg.text = full;
          span.textContent = full;
          els.chat.scrollTop = els.chat.scrollHeight;
        } else if (env.type === 'assistant.done') {
          if (typeof env.data.text === 'string' && env.data.text.length >= full.length) full = env.data.text;
          msg.text = full;
          span.textContent = full;
          doneMeta = env.data.kind || null;
          speech = env.data.speech || full;
          if (env.data.displayText) { full = env.data.displayText; msg.text = full; span.textContent = full; }
          const source = ({ knowledge:'FERRUM · Projektwissen', deterministic:'Ferrum · regelbasiert', clarification:'Rückfrage', personal:'Lokales Gedächtnis', reset:'Gespräch', local_focus:'Qwen · geprüfte Messwerte' })[doneMeta];
          const routing = env.data.routing;
          if (routing && typeof routing === 'object') {
            const label = routing.pathLabel || source || [env.data.provider || fields.provider || 'JARVIS', env.data.model || fields.model].filter(Boolean).join(' · ');
            const ms = typeof routing.latencyMs === 'number' ? `${routing.latencyMs} ms` : null;
            const fb = routing.fallbackUsed ? 'Fallback' : null;
            msg.meta = [label, ms, fb].filter(Boolean).join(' · ');
            if (routing.reason) tag.title = routing.reason;
          } else {
            msg.meta = source || [env.data.provider || fields.provider || 'JARVIS', env.data.model || fields.model].filter(Boolean).join(' · ');
          }
          tag.textContent = msg.meta;
          if (doneMeta === 'reset') {
            state.messages = [msg];
            els.chat.replaceChildren(span.parentElement);
            state.gatewayHistory = [];
          }
          state.activeJarvisTurn.completed = true;
          publishBrain('done', { text: full, speech, kind: doneMeta });
        } else if (env.type === 'assistant.error') {
          streamError = env.data;
        }
      },
    });
    if (myTurn !== state.turnSeq) return;
    if (streamError) {
      // E01-B: discard partial text on error; never show it as a complete answer.
      const textError = streamError.code === 'cancelled'
        ? 'JARVIS-Anfrage abgebrochen.'
        : `JARVIS-Fehler ${streamError.code}: ${streamError.message}`;
      msg.text = textError;
      span.textContent = textError;
      if (doneMeta) msg.meta = `JARVIS · ${doneMeta}`;
      addMessage('tool', `jarvis.error · ${streamError.code}${streamError.retryable ? ' · wiederholbar' : ''}`);
      setState('error');
      await sleep(1200);
      if (myTurn === state.turnSeq) setState('idle');
      return;
    }
    if (!full.trim()) {
      msg.text = 'JARVIS hat eine leere Antwort geliefert.';
      span.textContent = msg.text;
      setState('error');
      await sleep(1100);
      if (myTurn === state.turnSeq) setState('idle');
      return;
    }
    // Personal replies and JARVIS history must never enter the generic gateway provider.
    setState('speaking');
    if (state.ttsEnabled && doneMeta !== 'personal') {
      await speakText(speech || full);
      await sleep(180);
    } else {
      await sleep(500);
    }
    if (myTurn !== state.turnSeq) return;
    setState('success');
    await sleep(700);
    if (myTurn === state.turnSeq && state.name === 'success') setState('idle');
  } catch (err) {
    if (myTurn !== state.turnSeq) return;
    const aborted = err?.name === 'AbortError';
    const reason = aborted
      ? 'Abbruch durch den Nutzer'
      : err?.name === 'TimeoutError'
        ? 'Zeitlimit überschritten'
        : (err?.message || 'Netzwerkfehler');
    if (!aborted) {
      const code = err?.code ? `${err.code} · ` : '';
      tag.textContent = 'JARVIS · Fehler';
      publishBrain('error', { code: err.code || 'transport' });
      msg.text = err?.code === 'mode_blocked'
        ? 'Für freie Gespräche bitte LOCAL wählen. Systemfragen funktionieren auch in diesem Modus.'
        : `JARVIS · ${code}${reason}`;
      span.textContent = msg.text;
      addMessage('tool', `jarvis.transport · ${code}${reason}`);
      setState('error');
      await sleep(1200);
    }
    if (myTurn === state.turnSeq) setState('idle');
  } finally {
    if (state.activeJarvisTurn?.id === requestId) {
      state.activeJarvisTurn = null;
      $('#brain-stop').hidden = true;
    }
    if (abortGateway === controller) abortGateway = null;
  }
}

function cancelActiveJarvisTurn(markAborted = true) {
  const active = state.activeJarvisTurn;
  if (!active) return;
  state.activeJarvisTurn = null;
  $('#brain-stop').hidden = true;
  if (!active.completed) {
    publishBrain('cancelled', { id: active.id });
    if (active.turn) state.jarvisAdapter.cancel(active.turn).catch(() => {});
  }
  try {
    active.controller.abort();
  } catch { /* ignore */ }
  // Closing the SSE stream makes the gateway cancel the active JARVIS ask.
  if (markAborted && !active.completed && active.msg && active.span) {
    active.tag.textContent = 'JARVIS · gestoppt';
    active.msg.text = 'Antwort abgebrochen.';
    active.span.textContent = active.msg.text;
  }
}

function selectFreeTextAdapter() {
  const adapter = state.brainRouter?.freeTextAdapter();
  return adapter && adapter.id !== 'demo' ? adapter : null;
}

async function runFreeTextTurn(text, myTurn) {
  const adapter = selectFreeTextAdapter();
  if (!adapter) {
    setState('offline');
    addMessage('tool', 'brain.offline · kein Adapter verfügbar (JARVIS nicht verbunden, Gateway getrennt)');
    addMessage('assistant', gatewayFallbackText());
    await sleep(1300);
    if (myTurn === state.turnSeq && state.name === 'offline') setState('idle');
    return { adapter: 'offline' };
  }
  if (adapter.id === 'jarvis') await runJarvisTurn(text, myTurn, adapter);
  else await runGatewayTurn(text, myTurn);
  return { adapter: adapter.id };
}

async function sendMessage(raw, source = 'ui') {
  const text = String(raw ?? '').trim();
  if (!text) return;
  stopListeningInternal(false);
  cancelTts();

  if (state.pendingApproval) {
    state.turnSeq += 1;
    cancelActiveJarvisTurn(true);
    abortGateway?.abort();
    addMessage('user', text);
    els.prompt.value = '';
    await handleApprovalText(text);
    return;
  }

  if (text.startsWith('/') && state.brainRouter?.freeTextAdapter()?.id !== 'jarvis') {
    toast('Gedächtnisbefehle sind nur in JARVIS verfügbar.');
    return;
  }
  const myTurn = ++state.turnSeq;
  cancelActiveJarvisTurn(true);
  abortGateway?.abort();
  addMessage('user', text, source === 'voice' ? 'SPRACHEINGABE' : undefined);
  els.prompt.value = '';
  setState('thinking');

  if (state.brainPreference === 'jarvis' || selectFreeTextAdapter()?.id === 'jarvis') {
    if (!state.jarvisConnected || !state.jarvisAdapter.available()) {
      setState('offline');
      addMessage('assistant', 'JARVIS ist offline. Die Frage bleibt lokal.');
      return;
    }
    if (source !== 'text' && (text.startsWith('/') || state.jarvisStatus?.fields?.mode === 'ONLINE')) {
      addMessage('assistant', 'Befehle und Online-Freigaben bitte eintippen.');
      setState('idle');
      return;
    }
    await runJarvisTurn(text, myTurn, state.jarvisAdapter, source);
    return;
  }
  let reply;
  try {
    reply = await brain.respond(text);
  } catch (err) {
    if (myTurn !== state.turnSeq) return;
    setState('error');
    addMessage('assistant', `Interner Demo-Fehler: ${err?.message || 'unbekannt'}. Bitte erneut versuchen.`);
    await sleep(1300);
    if (myTurn === state.turnSeq) setState('idle');
    return;
  }
  if (myTurn !== state.turnSeq || !reply) return;

  if (reply.kind === 'tour') {
    await runTour(myTurn);
    return;
  }
  if (reply.kind === 'approval') {
    if (reply.tool) addMessage('tool', `approval.request · ${reply.tool}`);
    addMessage('assistant', reply.text);
    askApproval({ tool: reply.tool, action: reply.action });
    return;
  }
  if (reply.kind === 'gateway') {
    await runFreeTextTurn(text, myTurn);
    return;
  }
  if (!reply.text) return;

  if (reply.tool) {
    setState('tool');
    addMessage('tool', `${reply.tool} · ausgeführt`);
    await sleep(420);
    if (myTurn !== state.turnSeq) return;
  }
  await finishSpeaking(reply.text, myTurn);
}

// ------------------------------------------------------- audio + voice UI
function buildBars() {
  for (let i = 0; i < 24; i += 1) {
    const bar = document.createElement('i');
    els.audioBars.appendChild(bar);
    barEls.push(bar);
  }
}

// Driven by the renderer tick instead of its own animation loop.
function updateBars(t) {
  if (state.concept !== 'neural') return;
  if (t - barsLastUpdate < 45) return;
  barsLastUpdate = t;
  const sample = getVisualAudio();
  const activeState = state.name === 'speaking' || state.name === 'listening';
  const bars = sample?.bars || sample?.bands || [];
  for (let i = 0; i < barEls.length; i += 1) {
    let v = bars[i] ?? 0;
    // Browser fallback keeps its original synthetic state bars; the Voice Engine never uses them.
    if (!state.voiceConnected && sample.source === 'idle' && activeState) {
      const x = i / (barEls.length - 1);
      const shape = Math.sin(Math.PI * (0.1 + x * 0.8));
      const synth = Math.max(0.08, (0.5 + 0.28 * Math.sin(t * 0.006 + i * 0.55) + 0.14 * Math.sin(t * 0.013 + i * 1.3)) * shape);
      v = Math.max(v, synth);
    }
    // Connected engine without a fresh real frame: neutral bars, no simulated audio.
    if (state.voiceConnected && sample?.fresh === false) v = 0;
    barEls[i].style.height = `${(4 + clamp(v, 0, 1) * 36).toFixed(1)}px`;
  }
  let label;
  if (state.voiceConnected) {
    label = sample?.label || 'Voice Engine · kein Audiosignal';
  } else {
    label = sample.source === 'idle' && activeState ? 'synthetisch (zustandsbasiert)' : audioEngine.label();
  }
  if (label !== lastAudioSourceLabel) {
    lastAudioSourceLabel = label;
    if (els.audioSourceLabel) els.audioSourceLabel.textContent = label;
  }
  if (state.voiceConnected) renderVoiceEngineSourceLabel(label);
}

function triggerAudioDemo() {
  if (state.listening) {
    toast('Mikrofon ist aktiv. Beende zuerst die Spracheingabe.');
    return;
  }
  const ok = audioEngine.startDemo(5200);
  toast(ok ? 'Demo-Signal für rund 5 s aktiv – keine Aufnahme, kein Versand.' : 'Demo-Signal gerade nicht verfügbar.');
}

function interruptCurrentTurn() {
  state.turnSeq += 1;
  cancelActiveJarvisTurn(true);
  abortGateway?.abort();
  cancelTts();
}

function stopListeningInternal(restoreState = true) {
  const rec = state.recognition;
  state.recognition = null;
  if (rec) {
    try { rec.abort(); } catch { /* ignore */ }
  }
  if (state.listening) {
    state.listening = false;
    els.micBtn.setAttribute('aria-pressed', 'false');
    els.micBtn.classList.remove('is-active');
  }
  audioEngine?.stopMic();
  if (restoreState) {
    if (state.pendingApproval) setState('approval');
    else if (state.name === 'listening') setState('idle');
  }
}

async function startListening() {
  if (state.listening) {
    stopListeningInternal(true);
    return;
  }
  const SR = window.SpeechRecognition || window.webkitSpeechRecognition;
  if (!SR) {
    toast('Browser-Spracherkennung nicht verfügbar. Das Demo-Signal zeigt die Audiovisualisierung ohne Mikrofon.');
    triggerAudioDemo();
    return;
  }
  try {
    await audioEngine.startMic();
  } catch {
    toast('Mikrofonzugriff nicht möglich. Stattdessen startet das Demo-Signal.');
    triggerAudioDemo();
    return;
  }

  let rec;
  try {
    rec = new SR();
  } catch {
    audioEngine.stopMic();
    toast('Spracherkennung konnte nicht erstellt werden.');
    return;
  }
  interruptCurrentTurn();
  rec.lang = 'de-DE';
  rec.interimResults = true;
  rec.continuous = false;
  rec.maxAlternatives = 1;

  state.recognition = rec;
  state.listening = true;
  els.micBtn.setAttribute('aria-pressed', 'true');
  els.micBtn.classList.add('is-active');
  setState('listening');

  let finalText = '';
  let hadError = false;

  rec.onresult = (event) => {
    let interim = '';
    for (let i = event.resultIndex; i < event.results.length; i += 1) {
      const result = event.results[i];
      const chunk = result[0]?.transcript || '';
      if (result.isFinal) finalText += `${chunk} `;
      else interim += chunk;
    }
    if (finalText || interim) els.prompt.value = (finalText + interim).trim();
    if (finalText.trim()) {
      const text = finalText.trim();
      finalText = '';
      stopListeningInternal(false);
      sendMessage(text, 'voice');
    }
  };
  rec.onerror = (event) => {
    hadError = true;
    if (event.error !== 'aborted' && event.error !== 'no-speech') {
      toast(`Spracherkennung: ${event.error}. Du kannst tippen oder das Demo-Signal nutzen.`, 3600);
    }
  };
  rec.onend = () => {
    if (state.recognition !== rec) return;
    state.recognition = null;
    state.listening = false;
    els.micBtn.setAttribute('aria-pressed', 'false');
    els.micBtn.classList.remove('is-active');
    audioEngine.stopMic();
    if (state.pendingApproval) setState('approval');
    else if (!hadError || state.name === 'listening') setState('idle');
  };

  try {
    rec.start();
    toast('Spracheingabe aktiv. Die Browser-Spracherkennung kann Cloud-Dienste nutzen; das Mikrofon-Signal bleibt lokal für die Grafik.', 3200);
  } catch {
    state.recognition = null;
    state.listening = false;
    els.micBtn.setAttribute('aria-pressed', 'false');
    els.micBtn.classList.remove('is-active');
    audioEngine.stopMic();
    setState(state.pendingApproval ? 'approval' : 'idle');
    toast('Spracherkennung konnte nicht starten.');
  }
}

// --------------------------------------------------------------- self-test
function openDialog(dialog) {
  if (!dialog) return;
  if (typeof dialog.showModal === 'function') {
    if (!dialog.open) dialog.showModal();
  } else {
    dialog.setAttribute('open', '');
  }
}

function closeDialog(dialog) {
  if (!dialog) return;
  if (typeof dialog.close === 'function') dialog.close();
  else dialog.removeAttribute('open');
}

function renderSelftest(report) {
  els.selftestResults.replaceChildren();
  for (const check of report.checks) {
    const row = document.createElement('tr');
    const name = document.createElement('td');
    name.textContent = check.name;
    const expected = document.createElement('td');
    expected.textContent = check.expected;
    const received = document.createElement('td');
    received.textContent = check.received;
    const result = document.createElement('td');
    result.className = check.passed ? 'pass' : 'fail';
    result.textContent = check.passed ? 'bestanden' : 'nicht bestanden';
    row.append(name, expected, received, result);
    els.selftestResults.appendChild(row);
  }
  const passed = report.checks.filter((check) => check.passed).length;
  els.selftestSummary.dataset.status = passed === report.checks.length ? 'ok' : 'bad';
  els.selftestSummary.textContent = `${passed}/${report.checks.length} bestanden · ${new Date(report.timestamp).toLocaleString('de-DE')}`;
  els.selftestDownload.disabled = false;
}

function downloadSelftest() {
  if (!state.selftestReport) return;
  const blob = new Blob([JSON.stringify(state.selftestReport, null, 2)], { type: 'application/json' });
  const link = document.createElement('a');
  link.href = URL.createObjectURL(blob);
  link.download = `ferrum-selftest-${state.selftestReport.timestamp.replace(/[:.]/g, '-')}.json`;
  document.body.appendChild(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(link.href), 1000);
}

async function runSelfTest() {
  if (state.selftestRunning) return;
  state.selftestRunning = true;
  els.selftestRun.disabled = true;
  els.selftestDownload.disabled = true;
  els.selftestResults.replaceChildren();
  els.selftestSummary.dataset.status = 'idle';
  els.selftestSummary.textContent = 'Acht Prüfungen laufen …';

  const checks = [];
  const add = (id, name, expected, received, passed) => {
    checks.push({ id, name, expected, received, passed: !!passed });
  };
  const client = state.gatewayClient;
  const model = state.gatewayConfig?.model || 'ferrum-mock-1';
  const messages = [{ role: 'user', content: 'Selbsttest: Hallo' }];

  if (!client) {
    add('gateway_reachable', 'Gateway erreichbar', 'HTTP 200', 'keine Gateway-Konfiguration', false);
    add('wrong_token', 'Falsches Token abgelehnt', 'HTTP 401', 'kein Gateway', false);
    add('valid_token', 'Gültiges Token angenommen', 'HTTP 200', 'kein Gateway', false);
    add('non_streaming', 'Nicht-Streaming-Antwort', 'Textantwort', 'kein Gateway', false);
    add('streaming', 'Streaming in richtiger Reihenfolge', 'role → content → finish → [DONE]', 'kein Gateway', false);
    add('timeout', 'Zeitlimit greift', 'HTTP 502 mit Timeout-Grund', 'kein Gateway', false);
    add('abort', 'Abbruch durch den Nutzer', 'AbortError', 'kein Gateway', false);
  } else {
    try {
      const health = await client.health();
      add('gateway_reachable', 'Gateway erreichbar', 'HTTP 200', `HTTP 200 · ${health.service || 'ok'}`, true);
    } catch (err) {
      add('gateway_reachable', 'Gateway erreichbar', 'HTTP 200', err.message, false);
    }

    try {
      await client.health({ token: 'wrong-token' });
      add('wrong_token', 'Falsches Token abgelehnt', 'HTTP 401', 'unerwartet akzeptiert', false);
    } catch (err) {
      add('wrong_token', 'Falsches Token abgelehnt', 'HTTP 401', `HTTP ${err.status || '?'}`, err.status === 401);
    }

    try {
      await client.health();
      add('valid_token', 'Gültiges Token angenommen', 'HTTP 200', 'HTTP 200', true);
    } catch (err) {
      add('valid_token', 'Gültiges Token angenommen', 'HTTP 200', err.message, false);
    }

    try {
      const result = await client.complete(messages, { model });
      add('non_streaming', 'Nicht-Streaming-Antwort', 'Textantwort', result.content.slice(0, 90), result.content.length > 0);
    } catch (err) {
      add('non_streaming', 'Nicht-Streaming-Antwort', 'Textantwort', err.message, false);
    }

    try {
      const result = await client.stream(messages, { model });
      const role = result.events[0]?.choices?.[0]?.delta?.role;
      const finish = result.events.some((event) => event?.choices?.[0]?.finish_reason === 'stop');
      const passed = role === 'assistant' && result.content.length > 0 && finish && result.done;
      add('streaming', 'Streaming in richtiger Reihenfolge', 'role → content → finish → [DONE]', `role=${role || '–'}, content=${result.content.length}, finish=${finish}, done=${result.done}`, passed);
    } catch (err) {
      add('streaming', 'Streaming in richtiger Reihenfolge', 'role → content → finish → [DONE]', err.message, false);
    }

    try {
      await client.complete(messages, { model: 'ferrum-timeout-1', timeoutMs: 6000 });
      add('timeout', 'Zeitlimit greift', 'HTTP 502 mit Timeout-Grund', 'unerwartet HTTP 200', false);
    } catch (err) {
      const body = err.body || err.message || '';
      const passed = err.status === 502 && /timed out|All providers failed/i.test(body);
      add('timeout', 'Zeitlimit greift', 'HTTP 502 mit Timeout-Grund', `HTTP ${err.status || '?'} · ${body.slice(0, 110)}`, passed);
    }

    const controller = new AbortController();
    const slow = client.stream(messages, { model: 'ferrum-slow-1', signal: controller.signal, timeoutMs: 6000 });
    setTimeout(() => controller.abort(new DOMException('Nutzerabbruch', 'AbortError')), 120);
    try {
      await slow;
      add('abort', 'Abbruch durch den Nutzer', 'AbortError', 'Stream lief durch', false);
    } catch (err) {
      add('abort', 'Abbruch durch den Nutzer', 'AbortError', `${err.name}: ${err.message}`, err.name === 'AbortError');
    }
  }

  try {
    if (!bus || !state.lastPayload) throw new Error('Demo-Telemetrie nicht bereit');
    if (state.pendingApproval) throw new Error('Offener Freigabedialog');
    const before = state.telemetryLive ? bus.state.airflowMode : state.lastPayload.airflowMode;
    const mode = before === 'Silent' ? 'Auto' : 'Silent';
    const proposal = {
      tool: 'airflow.setMode',
      action: {
        type: 'airflow.setMode',
        mode,
        approvalText: `Selbsttest: Airflow → „${mode}“ (synthetische Demo, keine Hardware).`,
      },
    };
    askApproval(proposal);
    await sleep(80);
    const shown = !els.approval.hidden;
    await resolveApproval(true);
    await sleep(120);
    const after = state.telemetryLive ? bus.state.airflowMode : state.lastPayload?.airflowMode;
    const audited = els.cmdAudit.textContent.includes('freigegeben');
    add('approval', 'Freigabefluss im Demo', `Modus ${mode}`, `angezeigt=${shown}, Modus=${after}, Audit=${audited}`, shown && after === mode && audited);
  } catch (err) {
    add('approval', 'Freigabefluss im Demo', 'Freigabe angezeigt und angewendet', err.message, false);
  }

  const passed = checks.filter((check) => check.passed).length;
  const report = {
    version: DEMO_VERSION,
    timestamp: new Date().toISOString(),
    gateway: {
      url: state.gatewayConfig?.gatewayUrl || null,
      model: state.gatewayConfig?.model || null,
      status: state.gatewayStatus,
    },
    summary: { total: checks.length, passed, failed: checks.length - passed },
    checks,
  };
  state.selftestReport = report;
  renderSelftest(report);
  state.selftestRunning = false;
  els.selftestRun.disabled = false;
}

// ------------------------------------------------------------------ events
function bindEvents() {
  $$('.concept-btn').forEach((btn) => {
    btn.addEventListener('click', () => setConcept(btn.dataset.setConcept));
  });

  $$('.chip').forEach((chip) => {
    chip.addEventListener('click', () => {
      sendMessage(chip.dataset.prompt, 'chip');
      els.prompt.focus();
    });
  });

  $('#brain-stop').addEventListener('click', stopBrain);
  $('#brain-route').addEventListener('change', (event) => setBrainPreference(event.target.value));
  $('#brain-mode').addEventListener('change', (event) => {
    els.jarvisMode.value = event.target.value;
    applyJarvisMode();
  });
  $('#brain-reset').addEventListener('click', async () => {
    if (!state.jarvisConnected || state.activeJarvisTurn) return;
    await sendMessage('/neu', 'text');
  });
  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && state.activeJarvisTurn) stopBrain();
  });
  els.composer.addEventListener('submit', (event) => {
    event.preventDefault();
    sendMessage(els.prompt.value, 'text');
  });

  els.approveBtn.addEventListener('click', () => { resolveApproval(true); });
  els.denyBtn.addEventListener('click', () => { resolveApproval(false); });

  els.btnTamper.addEventListener('click', async () => {
    const res = await runTest('tamper');
    if (res) toast(`Test Manipulation: ${res.ok ? 'unerwartet akzeptiert' : res.reason}`, 2600);
  });
  els.btnReplay.addEventListener('click', async () => {
    const res = await runTest('replay');
    if (res) toast(`Test Replay: ${res.ok ? 'unerwartet akzeptiert' : res.reason}`, 2600);
  });
  els.btnStale.addEventListener('click', async () => {
    const res = await runTest('stale');
    if (res) toast(`Test Abgelaufen: ${res.ok ? 'unerwartet akzeptiert' : res.reason}`, 2600);
  });

  $$('[data-audio-demo]').forEach((btn) => btn.addEventListener('click', triggerAudioDemo));
  els.micBtn.addEventListener('click', () => { startListening(); });

  els.ttsBtn.addEventListener('click', () => {
    if (!('speechSynthesis' in window)) {
      toast('Browser-TTS ist nicht verfügbar.');
      return;
    }
    state.ttsEnabled = !state.ttsEnabled;
    els.ttsBtn.setAttribute('aria-pressed', String(state.ttsEnabled));
    els.ttsBtn.classList.toggle('is-active', state.ttsEnabled);
    if (!state.ttsEnabled) cancelTts();
    toast(state.ttsEnabled
      ? 'Browser-TTS aktiv. Die Stimme hängt vom System und dessen deutschen Stimmen ab.'
      : 'Browser-TTS aus.');
  });

  els.gatewayOpen.addEventListener('click', () => openDialog(els.gatewayDialog));
  els.gatewayClose.addEventListener('click', () => closeDialog(els.gatewayDialog));
  els.gatewayOk.addEventListener('click', () => closeDialog(els.gatewayDialog));
  els.gatewayRecheck.addEventListener('click', async () => {
    els.gatewayRecheck.disabled = true;
    const ok = await checkGateway();
    els.gatewayRecheck.disabled = false;
    toast(ok ? 'Gateway ist verbunden.' : `Gateway nicht erreichbar: ${state.gatewayDetail}`, 3600);
  });
  els.gatewayDialog.addEventListener('click', (event) => {
    if (event.target === els.gatewayDialog) closeDialog(els.gatewayDialog);
  });
  els.gatewayForm.addEventListener('submit', (event) => {
    event.preventDefault();
    closeDialog(els.gatewayDialog);
  });

  els.selftestOpen.addEventListener('click', () => {
    openDialog(els.selftestDialog);
    runSelfTest();
  });
  els.selftestClose.addEventListener('click', () => closeDialog(els.selftestDialog));
  els.selftestRun.addEventListener('click', () => runSelfTest());
  els.selftestDownload.addEventListener('click', downloadSelftest);
  els.selftestDialog.addEventListener('click', (event) => {
    if (event.target === els.selftestDialog) closeDialog(els.selftestDialog);
  });

  if (els.diagnosticsOpen) els.diagnosticsOpen.addEventListener('click', openDiagnostics);
  if (els.diagnosticsClose) els.diagnosticsClose.addEventListener('click', closeDiagnostics);
  if (els.diagnosticsDialog) {
    els.diagnosticsDialog.addEventListener('click', (event) => {
      if (event.target === els.diagnosticsDialog) closeDiagnostics();
    });
  }
  if (els.diagnosticsRefresh) {
    els.diagnosticsRefresh.addEventListener('click', async () => {
      await refreshDiagnostics();
      toast('Diagnose aktualisiert.');
    });
  }
  if (els.brainSelect) els.brainSelect.addEventListener('change', () => setBrainPreference(els.brainSelect.value));
  if (els.connRecheck) {
    els.connRecheck.addEventListener('click', async () => {
      els.connRecheck.disabled = true;
      const ok = await checkGateway();
      scheduleGatewayCheck();
      els.connRecheck.disabled = false;
      refreshRendererStats();
      toast(ok ? 'Gateway ist verbunden.' : `Gateway nicht erreichbar: ${state.gatewayDetail}`, 3600);
    });
  }
  if (els.connToggle) els.connToggle.addEventListener('click', () => { toggleConnection(); });
  if (els.jarvisModeApply) els.jarvisModeApply.addEventListener('click', () => { applyJarvisMode(); });
  if (els.jarvisModelApply) els.jarvisModelApply.addEventListener('click', () => { applyJarvisModel(); });
  if (els.jarvisTelemetryRefresh) {
    els.jarvisTelemetryRefresh.addEventListener('click', () => { loadJarvisTelemetry(); });
  }
  if (els.gamingToggle) {
    els.gamingToggle.addEventListener('click', () => {
      state.gamingManual = !state.gamingMode;
      syncGamingMode();
      refreshRendererStats();
    });
  }

  // ---- Voice Engine controls (only active while the local engine is connected)
  const voiceCommand = (promise, okMessage) => {
    if (!promise || typeof promise.then !== 'function') return;
    promise.then(() => { if (okMessage) toast(okMessage, 2200); }).catch(() => { /* Bridge meldet Fehler bereits per Toast */ });
  };
  const setVoicePtt = (pressed) => {
    if (!state.voiceConnected) return;
    if (pressed && state.voiceEngineStatus?.muted) {
      toast('Mikrofon ist stummgeschaltet – zuerst Mute aufheben.', 2800);
      return;
    }
    if (pressed === voicePttHeld) return;
    voicePttHeld = pressed;
    if (els.vePtt) {
      els.vePtt.classList.toggle('is-holding', pressed);
      els.vePtt.setAttribute('aria-pressed', String(pressed));
    }
    voiceCommand(state.voiceBridge?.ptt(pressed));
  };
  if (els.vePtt) {
    els.vePtt.addEventListener('pointerdown', (event) => {
      if (els.vePtt.disabled) return;
      event.preventDefault();
      try { els.vePtt.setPointerCapture?.(event.pointerId); } catch { /* ignore */ }
      setVoicePtt(true);
    });
    const release = (event) => {
      if (event) event.preventDefault();
      setVoicePtt(false);
    };
    els.vePtt.addEventListener('pointerup', release);
    els.vePtt.addEventListener('pointercancel', release);
    els.vePtt.addEventListener('lostpointercapture', () => setVoicePtt(false));
    els.vePtt.addEventListener('keydown', (event) => {
      if (event.code === 'Space' || event.key === ' ' || event.key === 'Enter') {
        if (event.repeat) return;
        event.preventDefault();
        setVoicePtt(true);
      }
    });
    els.vePtt.addEventListener('keyup', (event) => {
      if (event.code === 'Space' || event.key === ' ' || event.key === 'Enter') {
        event.preventDefault();
        setVoicePtt(false);
      }
    });
    els.vePtt.addEventListener('blur', () => setVoicePtt(false));
    els.vePtt.addEventListener('contextmenu', (event) => event.preventDefault());
  }
  if (els.veInterrupt) {
    els.veInterrupt.addEventListener('click', () => {
      if (!state.voiceConnected) return;
      voiceCommand(state.voiceBridge?.interrupt(), 'Voice Engine: unterbrochen.');
    });
  }
  if (els.veMode) {
    els.veMode.addEventListener('change', () => {
      if (!state.voiceConnected) return;
      const mode = els.veMode.value;
      voiceCommand(state.voiceBridge?.setMode(mode), `Voice-Modus: ${mode}.`);
    });
  }
  if (els.veListen) {
    els.veListen.addEventListener('click', () => {
      if (!state.voiceConnected) return;
      const next = !state.voiceEngineStatus?.hands_free;
      voiceCommand(state.voiceBridge?.setHandsFree(next), next ? 'Hands-free aktiv (VAD).' : 'Hands-free aus.');
    });
  }
  if (els.veWake) {
    els.veWake.addEventListener('click', () => {
      if (!state.voiceConnected) return;
      const next = !state.voiceEngineStatus?.wake_word;
      voiceCommand(state.voiceBridge?.setWakeWord(next), next ? 'Wake-Word aktiv („Hey Jarvis“, lokal).' : 'Wake-Word aus.');
    });
  }
  if (els.veMute) {
    els.veMute.addEventListener('click', () => {
      if (!state.voiceConnected) return;
      setVoiceMuted(!state.voiceEngineStatus?.muted);
    });
  }
  if (els.renderProfile) {
    els.renderProfile.addEventListener('change', () => {
      setRenderProfile(els.renderProfile.value);
      toast(`Renderprofil: ${RENDER_PROFILES[state.renderPrefs.profile]?.label || state.renderPrefs.profile}`, 2200);
    });
  }
  if (els.settingsOpen) els.settingsOpen.addEventListener('click', openVoiceSettings);
  if (els.settingsClose) els.settingsClose.addEventListener('click', () => { state.settingsDirty = false; closeDialog(els.settingsDialog); });
  if (els.settingsCancel) els.settingsCancel.addEventListener('click', () => { state.settingsDirty = false; closeDialog(els.settingsDialog); });
  if (els.settingsDialog) {
    els.settingsDialog.addEventListener('click', (event) => {
      if (event.target === els.settingsDialog) { state.settingsDirty = false; closeDialog(els.settingsDialog); }
    });
    els.settingsDialog.addEventListener('input', markSettingsDirty);
    els.settingsDialog.addEventListener('change', markSettingsDirty);
  }
  if (els.settingsForm) els.settingsForm.addEventListener('submit', saveVoiceSettings);
  if (els.vsVoiceIdEnroll) els.vsVoiceIdEnroll.addEventListener('click', enrollVoiceIdFromUI);
  if (els.vsVoiceIdConsent) els.vsVoiceIdConsent.addEventListener('change', renderVoiceIdUI);
  if (els.vsVoiceIdDelete) els.vsVoiceIdDelete.addEventListener('click', deleteVoiceIdFromUI);
  if (els.voiceDevicesRefresh) els.voiceDevicesRefresh.addEventListener('click', () => { loadVoiceDevices(true); });
  if (els.voiceReconnect) {
    els.voiceReconnect.addEventListener('click', () => {
      state.voiceBridge?.reconnect?.();
      toast('Voice Engine: Verbindung wird neu aufgebaut.', 2200);
    });
  }
  document.addEventListener('visibilitychange', () => {
    state.voiceBridge?.setPaused?.(document.hidden);
    if (document.hidden) return;
    if (state.gatewayClient && !state.gatewayManualPaused) {
      checkGateway().then(() => scheduleGatewayCheck());
    }
    visuals?.wake?.();
    refreshRendererStats();
  });
}

// -------------------------------------------------------------- debug / test API
function buildApi() {
  return {
    setConcept,
    sendMessage: (text) => sendMessage(text, 'api'),
    brain: Object.freeze({
      snapshot: brainState,
      interrupt: stopBrain,
      submit: (text) => {
        if (brainState().adapter !== 'jarvis' || !state.jarvisConnected || state.pendingApproval)
          return Promise.reject(new Error('JARVIS nicht verfügbar'));
        return sendMessage(text, 'voice');
      },
    }),
    getState: () => displayStateName(),
    getAppState: () => state.name,
    getConcept: () => state.concept,
    getMessages: () => state.messages.map((m) => ({ ...m })),
    getVerification: () => (state.lastVerification ? { ...state.lastVerification } : null),
    getTelemetry: () => ({
      payload: state.lastPayload ? { ...state.lastPayload } : null,
      verification: state.lastVerification ? { ...state.lastVerification } : null,
      keyFingerprint: bus?.fingerprint || null,
      lastAcceptedSeq: verifier?.lastAcceptedSeq ?? null,
      gatewayStatus: state.gatewayStatus,
      gatewayConfigured: !!state.gatewayClient,
    }),
    getAudit: () => els.cmdAudit.textContent,
    getFps: () => visuals.getFps(),
    verifyFresh: async () => {
      const r = await verifyFresh();
      return r ? { ok: r.ok, reason: r.reason, seq: r.seq ?? null, ageMs: r.ageMs ?? null, detail: r.detail } : null;
    },
    simulateTamper: async () => {
      const r = await runTest('tamper');
      return r ? { ...r } : null;
    },
    simulateReplay: async () => {
      const r = await runTest('replay');
      return r ? { ...r } : null;
    },
    simulateStale: async () => {
      const r = await runTest('stale');
      return r ? { ...r } : null;
    },
    resolveApproval: (approved) => resolveApproval(!!approved),
    getAudioSource: () => (state.voiceConnected ? (getVisualAudio().label || 'Voice Engine · kein Audiosignal') : audioEngine.label()),
    getGatewayStatus: () => ({ status: state.gatewayStatus, detail: state.gatewayDetail }),
    getSelftest: () => (state.selftestReport ? JSON.parse(JSON.stringify(state.selftestReport)) : null),
    runSelftest: () => runSelfTest(),
    getRendererStats: () => (visuals ? visuals.getStats() : null),
    setGamingMode: (on) => {
      state.gamingManual = !!on;
      syncGamingMode();
      refreshRendererStats();
      return state.gamingMode;
    },
    getBrainInfo: () => ({
      preference: state.brainPreference,
      active: state.brainRouter?.freeTextAdapter()?.id || null,
      adapters: state.brainRouter?.list() || [],
      jarvisConnected: !!state.jarvisConnected,
    }),
    setBrainPreference: (value) => setBrainPreference(value),
    getComponents: () => JSON.parse(JSON.stringify(state.components)),
    getCapabilities: () => ({
      gateway: state.gatewayCapabilities,
      jarvis: state.jarvisCapabilities,
      ui: ['streaming', 'selftest', 'diagnostics', 'capabilities', 'telemetry.live.prepared', 'voice.engine.prepared', 'voice.engine.local', 'voice.ptt', 'voice.vad', 'voice.barge-in', 'voice.wake-word', 'voice.tidal-lattice', 'renderer.adaptive-fps', 'voice.hands-free', 'voice.follow-up', 'voice.mute', 'voice.settings', 'voice.voice-id', 'voice.normalization', 'renderer.render-profiles'],
    }),
    getDiagnostics: () => JSON.parse(JSON.stringify({
      gateway: state.gatewayDiagnostics,
      jarvis: state.jarvisStatus,
      jarvisRouting: state.jarvisRoutingDiagnostics,
      connection: {
        status: state.gatewayStatus,
        detail: state.gatewayDetail,
        manualPaused: state.gatewayManualPaused,
        failures: state.gatewayFailures,
        nextDelayMs: nextCheckDelay(),
      },
      telemetry: {
        live: !!state.telemetryLive,
        source: state.telemetryLive?.snapshot.source || 'ferrum-core-demo',
        trust: state.telemetryLive?.snapshot.trust || 'demo-synthetic',
      },
      voice: state.voiceBridge ? {
        ...state.voiceBridge.getSnapshot(),
        displayState: displayStateName(),
        visualAudio: state.voiceConnected ? getVisualAudio() : null,
        voiceLayer: state.voiceLayer?.list() || [],
      } : null,
    })),
    ingestLiveTelemetry: (snapshot) => ingestLiveTelemetry(snapshot),
    getTelemetrySource: () => ({
      mode: state.telemetryLive ? 'live' : 'demo',
      source: state.telemetryLive?.snapshot.source || 'ferrum-core-demo',
      trust: state.telemetryLive?.snapshot.trust || 'demo-synthetic',
      live: !!state.telemetryLive,
      contract: PROTO,
      release: CONTRACT_RELEASE,
    }),
    refreshDiagnostics: async () => {
      await refreshDiagnostics();
      return true;
    },
    getVoiceInfo: () => (state.voiceLayer ? state.voiceLayer.list() : []),
    getVoiceEngine: () => (state.voiceBridge ? { ...state.voiceBridge.getSnapshot(), displayState: displayStateName(), appState: state.name } : { connected: false, connection: 'unavailable' }),
    voicePtt: (pressed) => {
      if (!state.voiceBridge) return Promise.reject(new Error('Voice Engine nicht bereit'));
      return state.voiceBridge.ptt(!!pressed);
    },
    voiceInterrupt: () => (state.voiceBridge ? state.voiceBridge.interrupt() : Promise.reject(new Error('Voice Engine nicht bereit'))),
    voiceSetMode: (mode) => (state.voiceBridge ? state.voiceBridge.setMode(mode) : Promise.reject(new Error('Voice Engine nicht bereit'))),
    voiceSetHandsFree: (enabled) => (state.voiceBridge ? state.voiceBridge.setHandsFree(!!enabled) : Promise.reject(new Error('Voice Engine nicht bereit'))),
    voiceSetWakeWord: (enabled) => (state.voiceBridge ? state.voiceBridge.setWakeWord(!!enabled) : Promise.reject(new Error('Voice Engine nicht bereit'))),
    voiceSetMuted: (muted) => (state.voiceBridge ? state.voiceBridge.setMuted(!!muted) : Promise.reject(new Error('Voice Engine nicht bereit'))),
    voiceSettings: () => (state.voiceBridge ? state.voiceBridge.fetchSettings() : Promise.reject(new Error('Voice Engine nicht bereit'))),
    voiceUpdateSettings: (patch) => (state.voiceBridge ? state.voiceBridge.updateSettings(patch || {}) : Promise.reject(new Error('Voice Engine nicht bereit'))),
    voiceIdStatus: () => (state.voiceBridge ? state.voiceBridge.fetchVoiceId() : Promise.reject(new Error('Voice Engine nicht bereit'))),
    voiceIdEnroll: (durationMs) => (state.voiceBridge ? state.voiceBridge.enrollVoiceId(durationMs || 6000) : Promise.reject(new Error('Voice Engine nicht bereit'))),
    voiceIdDelete: () => (state.voiceBridge ? state.voiceBridge.deleteVoiceId() : Promise.reject(new Error('Voice Engine nicht bereit'))),
    getRenderProfile: () => (visuals ? visuals.getRenderProfile() : null),
    setRenderProfile: (profile) => { setRenderProfile(profile); return visuals?.getRenderProfile(); },
    setRenderProfileOptions: (opts) => { setRenderProfileOptions(opts || {}); return visuals?.getRenderProfile(); },
    openVoiceSettings: () => { openVoiceSettings(); return true; },
    voiceDevices: () => (state.voiceBridge ? state.voiceBridge.fetchDevices() : Promise.reject(new Error('Voice Engine nicht bereit'))),
    voiceReconnect: () => { state.voiceBridge?.reconnect?.(); return true; },
    getVisualAudio: () => {
      const sample = getVisualAudio();
      return sample ? { ...sample, bands: Array.isArray(sample.bands) ? [...sample.bands] : undefined, bars: Array.isArray(sample.bars) ? [...sample.bars] : undefined } : null;
    },
    loadJarvisTelemetry: (opts) => loadJarvisTelemetry(opts || {}),
    getJarvisTelemetry: () => (state.jarvisTelemetry
      ? JSON.parse(JSON.stringify({ ...state.jarvisTelemetry, error: state.jarvisTelemetryError }))
      : (state.jarvisTelemetryError ? { error: state.jarvisTelemetryError } : null)),
    toggleConnection: () => toggleConnection(),
    getConnection: () => ({
      status: state.gatewayStatus,
      detail: state.gatewayDetail,
      manualPaused: state.gatewayManualPaused,
      failures: state.gatewayFailures,
      jarvisConnected: !!state.jarvisConnected,
      jarvis: state.jarvisStatus,
    }),
  };
}

async function init() {
  audioEngine = createAudioEngine();
  state.voiceLayer = createVoiceLayer();
  initComponents();
  visuals = createVisuals({
    getState: () => displayStateName(),
    getAudio: () => getVisualAudio(),
    getPayload: () => state.lastPayload,
    onTick: (t) => updateBars(t),
  });
  loadRenderPrefs();
  applyRenderProfile();
  brain = createDemoBrain({
    getPayload: () => state.lastPayload,
    verifyFresh: () => verifyFresh(),
    canUseGateway: () => state.brainRouter?.freeTextAvailable() ?? false,
    wantsFreeText: () => state.brainPreference !== 'demo',
  });
  state.gatewayAdapter = createGatewayChatAdapter({
    getClient: () => state.gatewayClient,
    isAvailable: () => state.gatewayStatus === 'connected' && !state.gatewayManualPaused,
    getModel: () => state.gatewayConfig?.model || 'ferrum-mock-1',
    systemPrompt: GATEWAY_SYSTEM,
  });
  state.jarvisAdapter = createJarvisAdapter({
    getClient: () => state.gatewayClient,
    isAvailable: () => state.gatewayStatus === 'connected' && state.jarvisConnected === true,
  });
  state.demoAdapter = createDemoAdapter({ brain });
  state.brainRouter = createBrainRouter({
    adapters: [state.demoAdapter, state.jarvisAdapter, state.gatewayAdapter],
    getPreferred: () => state.brainPreference,
  });

  bindEvents();
  buildBars();
  startClock();
  window.__ferrum = buildApi();
  setConcept('industrial');
  addMessage('assistant', 'Willkommen bei FERRUM Evolution. Wähle JARVIS für deine Fragen oder Demo für die Simulation. Die Sensorkarten zeigen die jeweils markierte Quelle.');
  setState('idle');
  visuals.start();
  updateBars(performance.now());
  renderComponents();
  renderCapabilities();
  refreshVoiceDetail();
  renderVoiceEngineUI();
  refreshRendererStats();
  setTelemetrySourceUI();
  await initTelemetry();
  await initGateway();
  initVoiceEngine();
  scheduleLiveTelemetry(700);
  renderComponents();
  renderCapabilities();
  updateBrainLabel();
  refreshRendererStats();
  renderVoiceEngineUI();
  refreshVoiceDetail();
}

window.__ferrumReady = init();
