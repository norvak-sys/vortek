import test from 'node:test';
import assert from 'node:assert/strict';
import {
  DEFAULT_VOICE_URL,
  resolveVoiceConfig,
  createSseParser,
  voiceEventToState,
  createVoiceBridge,
} from '../js/voice-bridge.js';

const TOKEN = 'test-token-0123456789abcdef';

test('resolveVoiceConfig nutzt Standard-URL und Loopback-Token ohne Logging', () => {
  assert.deepEqual(resolveVoiceConfig({ token: TOKEN }), { voiceUrl: DEFAULT_VOICE_URL, token: TOKEN });
  assert.deepEqual(resolveVoiceConfig({ token: TOKEN, voiceUrl: 'http://localhost:8788/' }), {
    voiceUrl: 'http://localhost:8788',
    token: TOKEN,
  });
  assert.deepEqual(resolveVoiceConfig({ voiceToken: 'voice-token-0123456789', token: TOKEN }), {
    voiceUrl: DEFAULT_VOICE_URL,
    token: 'voice-token-0123456789',
  });
  assert.deepEqual(resolveVoiceConfig({ token: TOKEN, voiceUrl: 'http://127.0.0.1:9999/some/path' }), {
    voiceUrl: 'http://127.0.0.1:9999',
    token: TOKEN,
  });
});

test('resolveVoiceConfig lehnt unsichere URLs und fehlende Tokens ab', () => {
  assert.throws(() => resolveVoiceConfig({}), /Token/);
  assert.throws(() => resolveVoiceConfig({ token: 'kurz' }), /Token/);
  assert.throws(() => resolveVoiceConfig({ token: TOKEN, voiceUrl: 'http://example.com:8788' }), /Loopback/);
  assert.throws(() => resolveVoiceConfig({ token: TOKEN, voiceUrl: 'http://192.168.1.5:8788' }), /Loopback/);
  assert.throws(() => resolveVoiceConfig({ token: TOKEN, voiceUrl: 'ftp://127.0.0.1:8788' }), /http/);
  assert.throws(() => resolveVoiceConfig({ token: TOKEN, voiceUrl: 'http://user:pass@127.0.0.1:8788' }), /Zugangsdaten/);
  assert.throws(() => resolveVoiceConfig({ token: TOKEN, voiceUrl: 'keine url' }), /gültige URL/);
  // Error messages never echo the token itself.
  try {
    resolveVoiceConfig({ token: 'too-short' });
  } catch (err) {
    assert.ok(!err.message.includes('too-short'));
  }
});

test('SSE-Parser verarbeitet chunkweise Frames, CRLF, Kommentare und Mehrzeilendaten', () => {
  const parser = createSseParser();
  const text = [
    ': keepalive',
    'event: voice.snapshot',
    'data: {"proto":"ferrum.voice.v1","type":"voice.snapshot","seq":1,"data":{"state":"idle"}}',
    '',
    'event: voice.state',
    'data: {"type":"voice.state","seq":2,"data":{"state":"listening"}}',
    '',
    'data: multi',
    'data: line',
    '',
    'data: {invalid json',
    '',
  ].join('\r\n') + '\r\n';
  const events = [];
  // Feed in awkward 7-char chunks to exercise buffering across chunk boundaries.
  for (let i = 0; i < text.length; i += 7) {
    events.push(...parser.push(text.slice(i, i + 7)));
  }
  assert.equal(events.length, 4);
  assert.equal(events[0].type, 'voice.snapshot');
  assert.equal(events[0].data.state, 'idle');
  assert.equal(events[1].type, 'voice.state');
  assert.deepEqual(events[2], { type: 'message', data: 'multi\nline' });
  assert.deepEqual(events[3], { type: 'message', data: '{invalid json' });
  parser.reset();
  assert.deepEqual(parser.push('event: x\ndata: {"a":1}\n\n'), [{ a: 1, type: 'x' }]);
});

test('voiceEventToState aktualisiert Status aus echten Engine-Events', () => {
  const initial = {
    state: 'idle',
    mode: 'normal',
    detail: '',
    listen_mode: 'ptt',
    ptt_down: false,
    hands_free: false,
    wake_word: false,
    turn_id: null,
    capturing: false,
  };
  assert.deepEqual(voiceEventToState(initial, { type: 'voice.snapshot', data: { state: 'thinking', mode: 'normal' } }), {
    state: 'thinking',
    mode: 'normal',
  });
  assert.deepEqual(voiceEventToState(initial, { type: 'voice.state', data: { state: 'listening', detail: 'aufnahme', turnId: 't-1', capturing: true } }), {
    ...initial,
    state: 'listening',
    detail: 'aufnahme',
    turn_id: 't-1',
    capturing: true,
  });
  assert.equal(voiceEventToState(initial, { type: 'voice.state', data: { state: 'interrupted', mode: 'normal' } }).state, 'interrupted');
  assert.equal(voiceEventToState(initial, { type: 'voice.state', data: { state: 'offline' } }).state, 'offline');
  assert.equal(voiceEventToState(initial, { type: 'voice.state', data: { state: 'gaming' } }).state, 'gaming');
  assert.equal(voiceEventToState(initial, { type: 'voice.mode', data: { mode: 'gaming' } }).mode, 'gaming');
  assert.equal(voiceEventToState(initial, { type: 'voice.wake', data: { enabled: true } }).wake_word, true);
  const withMetrics = voiceEventToState(initial, { type: 'voice.metrics', data: { ttfa_ms: 120 } });
  assert.equal(withMetrics.last_metrics.ttfa_ms, 120);
  assert.equal(withMetrics.recent_metrics.length, 1);
  assert.equal(voiceEventToState(initial, { type: 'voice.audio', data: { level: 0.3 } }).audio.level, 0.3);
  assert.equal(voiceEventToState(initial, { type: 'voice.stt', data: {} }), initial);
  assert.equal(voiceEventToState(initial, null), initial);
});

function makeSseResponse(blocks) {
  const encoder = new TextEncoder();
  const stream = new ReadableStream({
    start(controller) {
      for (const block of blocks) controller.enqueue(encoder.encode(block));
      // Keep the stream open; the test stops the bridge explicitly.
    },
  });
  return new Response(stream, { status: 200, headers: { 'Content-Type': 'text/event-stream' } });
}

test('Bridge: Auth-Header, SSE-Events, echte Audioframes und Kommandos gegen Fake-Fetch', async () => {
  const calls = [];
  const statusSnapshot = {
    proto: 'ferrum.voice.v1',
    version: '0.1.0',
    state: 'idle',
    mode: 'normal',
    detail: '',
    listen_mode: 'ptt',
    ptt_down: false,
    hands_free: false,
    wake_word: false,
    barge_in: true,
    stt: { provider: 'local-worker', mock: false },
    tts: { provider: 'local-worker', mock: false },
    brain: { provider: 'mock-brain', mock: true },
  };
  const fetchImpl = async (url, init = {}) => {
    calls.push({ url, method: init.method || 'GET', headers: init.headers || {}, body: init.body });
    if (url.endsWith('/health')) {
      return new Response(JSON.stringify({ ok: true, service: 'ferrum-voice', proto: 'ferrum.voice.v1' }), { status: 200 });
    }
    if (url.endsWith('/v1/voice/status')) {
      return new Response(JSON.stringify(statusSnapshot), { status: 200 });
    }
    if (url.endsWith('/v1/voice/events')) {
      return makeSseResponse([
        `event: voice.snapshot\ndata: ${JSON.stringify({ type: 'voice.snapshot', seq: 1, data: statusSnapshot })}\n\n`,
        `event: voice.state\ndata: ${JSON.stringify({ type: 'voice.state', seq: 2, data: { state: 'listening', detail: 'aufnahme', mode: 'normal', listenMode: 'ptt', turnId: 'turn-1', capturing: true } })}\n\n`,
        `event: voice.audio\ndata: ${JSON.stringify({ type: 'voice.audio', seq: 3, data: { source: 'microphone', live: true, mock: false, provider: 'cpal', level: 0.4, bands: new Array(24).fill(0.2), speech: true } })}\n\n`,
        `event: voice.state\ndata: ${JSON.stringify({ type: 'voice.state', seq: 4, data: { state: 'speaking', detail: 'tts', turnId: 'turn-1' } })}\n\n`,
      ]);
    }
    if (url.endsWith('/v1/voice/mode')) {
      return new Response(JSON.stringify({ ok: true, mode: 'gaming', status: { ...statusSnapshot, state: 'gaming', mode: 'gaming' } }), { status: 200 });
    }
    if (url.endsWith('/v1/voice/interrupt')) {
      return new Response(JSON.stringify({ ok: true, status: { ...statusSnapshot, state: 'interrupted', mode: 'normal' } }), { status: 200 });
    }
    return new Response('{}', { status: 404 });
  };

  const seenStates = [];
  const seenAudio = [];
  let connection = null;
  const bridge = createVoiceBridge({
    getRawConfig: () => ({ token: TOKEN, voiceUrl: 'http://127.0.0.1:8788' }),
    fetchImpl,
    onConnection: (info) => { connection = info; },
    onState: (name) => { seenStates.push(name); },
    onAudio: (frame) => { seenAudio.push(frame); },
  });

  bridge.start();
  const deadline = Date.now() + 2000;
  while (Date.now() < deadline) {
    const snap = bridge.getSnapshot();
    if (snap.connected && seenAudio.length >= 1 && seenStates.includes('speaking')) break;
    await new Promise((r) => setTimeout(r, 10));
  }
  assert.equal(connection?.connected, true);
  assert.equal(bridge.getSnapshot().status.state, 'speaking');
  assert.equal(bridge.getSnapshot().status.turn_id, 'turn-1');
  assert.equal(bridge.getSnapshot().status.capturing, true);
  assert.deepEqual(seenStates.slice(0, 2), ['listening', 'speaking']);
  assert.equal(seenAudio.length, 1);
  assert.equal(seenAudio[0].source, 'microphone');
  assert.equal(seenAudio[0].live, true);
  assert.equal(seenAudio[0].bands.length, 24);
  assert.ok(Number.isFinite(seenAudio[0].receivedAt));
  const sseCall = calls.find((c) => c.url.endsWith('/v1/voice/events'));
  assert.equal(sseCall.headers.Authorization, `Bearer ${TOKEN}`);
  assert.equal(sseCall.headers.Accept, 'text/event-stream');
  for (const call of calls) {
    assert.equal(call.headers.Authorization, `Bearer ${TOKEN}`, `Auth-Header fehlt bei ${call.url}`);
  }

  // Commands send JSON + auth and adopt ack status.
  const ack = await bridge.setMode('gaming');
  assert.equal(ack.ok, true);
  assert.equal(bridge.getSnapshot().status.state, 'gaming');
  assert.equal(bridge.getSnapshot().status.mode, 'gaming');
  const modeCall = calls.find((c) => c.url.endsWith('/v1/voice/mode'));
  assert.equal(modeCall.method, 'POST');
  assert.deepEqual(JSON.parse(modeCall.body), { mode: 'gaming' });

  // Pause aborts SSE and marks disconnected without a token leak.
  bridge.setPaused(true);
  assert.equal(bridge.getSnapshot().paused, true);
  assert.equal(bridge.getSnapshot().connected, false);
  assert.ok(!JSON.stringify(bridge.getSnapshot()).includes(TOKEN), 'Snapshot darf Token nicht enthalten');
  bridge.setPaused(false);
  await new Promise((r) => setTimeout(r, 20));
  bridge.stop();
  assert.equal(bridge.getSnapshot().connected, false);
});

test('Bridge: fehlende Konfiguration führt zu ehrlichem Fehlerstatus statt Absturz', async () => {
  let info = null;
  const bridge = createVoiceBridge({
    getRawConfig: () => ({}),
    fetchImpl: async () => { throw new Error('darf nicht aufgerufen werden'); },
    onConnection: (v) => { info = v; },
  });
  bridge.start();
  await new Promise((r) => setTimeout(r, 5));
  assert.equal(info?.connected, false);
  assert.match(info?.error || '', /Token/);
  assert.equal(bridge.getSnapshot().lastAudio, null);
  bridge.stop();
  assert.equal(info?.connected, false);
});

test('voiceEventToState verarbeitet V03-Events: muted, settings, voiceid, turn outcome', () => {
  const initial = {
    state: 'idle',
    mode: 'normal',
    muted: false,
    hands_free: true,
    wake_word: true,
    wake_phrases: ['hey jarvis'],
    voice_id: { enabled: false, available: true, enrolled: false, threshold: 0.72 },
    settings: { tts_speed: 1.0, volume: 1.0, wake_sensitivity: 0.55 },
  };
  const muted = voiceEventToState(initial, { type: 'voice.muted', data: { muted: true, state: 'muted' } });
  assert.equal(muted.muted, true);
  assert.equal(initial.muted, false);

  const fromSettings = voiceEventToState(initial, {
    type: 'voice.settings',
    data: {
      restartRequired: false,
      settings: {
        tts_speed: 1.1,
        volume: 0.8,
        wake_sensitivity: 0.7,
        wake_phrases: ['hey jarvis', 'jarvis'],
        hands_free: false,
        wake_word: false,
        muted: false,
        wake_engine: 'hybrid',
      },
    },
  });
  assert.equal(fromSettings.tts_speed, 1.1);
  assert.equal(fromSettings.volume, 0.8);
  assert.equal(fromSettings.wake_sensitivity, 0.7);
  assert.deepEqual(fromSettings.wake_phrases, ['hey jarvis', 'jarvis']);
  assert.equal(fromSettings.hands_free, false);
  assert.equal(fromSettings.wake_word, false);
  assert.equal(fromSettings.wake_engine, 'hybrid');
  assert.equal(fromSettings.restart_required, false);

  const fromVoiceId = voiceEventToState(initial, {
    type: 'voice.voiceid',
    data: { phase: 'enroll_ok', action: 'enroll', status: { enabled: true, available: true, enrolled: true, threshold: 0.72, detail: 'ok' } },
  });
  assert.equal(fromVoiceId.voice_id.enrolled, true);
  assert.equal(fromVoiceId.voice_id.detail, 'ok');
  assert.equal(fromVoiceId.voice_id.available, true);

  const outcome = voiceEventToState(initial, {
    type: 'voice.turn',
    data: { phase: 'final', outcome: 'clarify', turnId: 't-9' },
  });
  assert.equal(outcome.last_outcome, 'clarify');
  assert.equal(outcome.last_turn_id, 't-9');
});

test('Bridge: V03-Kommandos (Mute, Settings, Voice-ID) senden Auth und übernehmen Status', async () => {
  const TOKEN2 = 'test-token-0123456789abcdef';
  const calls = [];
  const status = {
    state: 'idle', mode: 'normal', muted: false, hands_free: true, wake_word: true,
    settings: { tts_speed: 1.0, volume: 1.0, wake_sensitivity: 0.55, wake_phrases: ['hey jarvis'], muted: false },
    voice_id: { enabled: false, available: true, enrolled: false, threshold: 0.72 },
  };
  const fetchImpl = async (url, init = {}) => {
    calls.push({ url, method: init.method || 'GET', headers: init.headers || {}, body: init.body });
    if (url.endsWith('/health')) return new Response(JSON.stringify({ ok: true, service: 'ferrum-voice' }), { status: 200 });
    if (url.endsWith('/v1/voice/status')) return new Response(JSON.stringify(status), { status: 200 });
    if (url.endsWith('/v1/voice/events')) return makeSseResponse([]);
    if (url.endsWith('/v1/voice/mute')) {
      return new Response(JSON.stringify({ ok: true, muted: true, status: { ...status, muted: true, state: 'muted' } }), { status: 200 });
    }
    if (url.endsWith('/v1/voice/settings') && (init.method || 'GET') === 'GET') {
      return new Response(JSON.stringify({ ok: true, settings: { ...status.settings, volume: 0.9 }, voiceId: status.voice_id }), { status: 200 });
    }
    if (url.endsWith('/v1/voice/settings') && init.method === 'POST') {
      return new Response(JSON.stringify({
        ok: true,
        restartRequired: false,
        settings: { ...status.settings, volume: 0.9, tts_speed: 1.1 },
        status: { ...status, settings: { ...status.settings, volume: 0.9, tts_speed: 1.1 } },
      }), { status: 200 });
    }
    if (url.endsWith('/v1/voice/voiceid') && (init.method || 'GET') === 'GET') {
      return new Response(JSON.stringify({ ok: true, voiceId: { ...status.voice_id, enrolled: true } }), { status: 200 });
    }
    if (url.endsWith('/v1/voice/voiceid/enroll')) {
      return new Response(JSON.stringify({ ok: true, enrolling: true, status: { ...status, listen_mode: 'enroll' } }), { status: 200 });
    }
    if (url.endsWith('/v1/voice/voiceid/delete')) {
      return new Response(JSON.stringify({ ok: true, voiceId: { ...status.voice_id, enrolled: false } }), { status: 200 });
    }
    return new Response('{}', { status: 404 });
  };
  const bridge = createVoiceBridge({
    getRawConfig: () => ({ token: TOKEN2, voiceUrl: 'http://127.0.0.1:8788' }),
    fetchImpl,
  });
  bridge.start();
  const deadline = Date.now() + 2000;
  while (Date.now() < deadline && !bridge.getSnapshot().connected) await new Promise((r) => setTimeout(r, 10));
  assert.equal(bridge.getSnapshot().connected, true);

  const muteAck = await bridge.setMuted(true);
  assert.equal(muteAck.ok, true);
  assert.equal(bridge.getSnapshot().status.muted, true);
  const muteCall = calls.find((c) => c.url.endsWith('/v1/voice/mute'));
  assert.equal(muteCall.method, 'POST');
  assert.deepEqual(JSON.parse(muteCall.body), { muted: true });

  const settingsRes = await bridge.fetchSettings();
  assert.equal(settingsRes.settings.volume, 0.9);
  const updateAck = await bridge.updateSettings({ volume: 0.9, tts_speed: 1.1 });
  assert.equal(updateAck.restartRequired, false);
  assert.equal(bridge.getSnapshot().status.settings.volume, 0.9);
  const postCall = calls.find((c) => c.url.endsWith('/v1/voice/settings') && c.method === 'POST');
  assert.deepEqual(JSON.parse(postCall.body), { volume: 0.9, tts_speed: 1.1 });

  const vi = await bridge.fetchVoiceId();
  assert.equal(vi.voiceId.enrolled, true);
  await bridge.enrollVoiceId(5000);
  const enrollCall = calls.find((c) => c.url.endsWith('/v1/voice/voiceid/enroll'));
  assert.deepEqual(JSON.parse(enrollCall.body), { durationMs: 5000 });
  await bridge.deleteVoiceId();

  for (const call of calls) {
    assert.equal(call.headers.Authorization, `Bearer ${TOKEN2}`, `Auth-Header fehlt bei ${call.url}`);
  }
  bridge.stop();
});
