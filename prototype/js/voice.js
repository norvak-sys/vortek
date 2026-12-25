// FERRUM E01-A/V01 · voice layer
// The browser engine is available as a fallback. The local FERRUM Voice Engine
// (voice-engine/, sherpa-onnx + Piper via CPAL) registers here with the same
// small surface; availability is only reported when the engine is connected.

export function createVoiceLayer() {
  const engines = new Map();

  function register(engine) {
    if (!engine || typeof engine.id !== 'string') throw new Error('Voice-Engine braucht eine id');
    engines.set(engine.id, engine);
    return engine;
  }

  register({
    id: 'browser',
    label: 'Browser-Sprache',
    kind: 'browser',
    active: true,
    ttsAvailable: () => 'speechSynthesis' in window,
    recognitionAvailable: () => !!(window.SpeechRecognition || window.webkitSpeechRecognition),
    capabilities: ['tts.browser', 'stt.browser'],
    note: 'Browser-TTS und optionale Browser-Spracherkennung; hängt vom System und dessen Stimmen ab.',
  });

  const engineEntry = register({
    id: 'ferrum-voice',
    label: 'FERRUM Voice Engine',
    kind: 'external',
    active: false,
    connected: false,
    mock: false,
    ttsAvailable: () => engineEntry.connected,
    recognitionAvailable: () => engineEntry.connected,
    capabilities: ['tts.local.planned', 'stt.local.planned', 'wake-word.planned', 'barge-in.planned'],
    note: 'Lokale Voice Engine (sherpa-onnx, Piper, CPAL); nicht angeschlossen.',
  });

  /** Called by the UI bridge with real connection/provider facts. */
  function setVoiceEngine(info = {}) {
    const connected = info.connected === true;
    const mock = info.mock === true;
    const state = typeof info.state === 'string' ? info.state : null;
    engineEntry.connected = connected;
    engineEntry.active = connected;
    engineEntry.mock = mock;
    if (connected) {
      engineEntry.capabilities = [
        'tts.local', 'stt.local', 'vad.energy', 'ptt', 'barge-in', 'wake-word.stt-gate', 'tidal-lattice',
      ];
      engineEntry.note = `Lokal verbunden${state ? ` · Zustand ${state}` : ''}${mock ? ' · MOCK-Provider aktiv' : ' · echte Provider'}.`;
    } else {
      engineEntry.capabilities = ['tts.local.planned', 'stt.local.planned', 'wake-word.planned', 'barge-in.planned'];
      engineEntry.note = 'Lokale Voice Engine (sherpa-onnx, Piper, CPAL); nicht angeschlossen.';
    }
  }

  return {
    engines,
    register,
    setVoiceEngine,
    active: () => (engineEntry.connected ? engineEntry : engines.get('browser')),
    list: () => [...engines.values()].map((engine) => ({
      id: engine.id,
      label: engine.label,
      kind: engine.kind,
      available: engine.id === 'browser'
        ? (engine.ttsAvailable() || engine.recognitionAvailable())
        : !!engine.connected,
      active: !!engine.active,
      mock: !!engine.mock,
      ttsAvailable: engine.ttsAvailable(),
      recognitionAvailable: engine.recognitionAvailable(),
      capabilities: [...engine.capabilities],
      note: engine.note,
    })),
    capabilities: () => [...engines.values()].flatMap((engine) => [...engine.capabilities]),
  };
}
