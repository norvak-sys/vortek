// FERRUM V01 · UI bridge to the local Voice Engine (127.0.0.1:8788)
// - fetch + SSE (Bearer token from ui-config.js / window.__FERRUM_CONFIG__)
// - no gateway change, no token logging
// - pauses when the tab is hidden, reconnects with capped backoff
// Pure helpers (resolveVoiceConfig, createSseParser, voiceEventToState) are
// exported for Node tests.

export const DEFAULT_VOICE_URL = 'http://127.0.0.1:8788';
export const VOICE_PROTO = 'ferrum.voice.v1';

const LOOPBACK_HOSTS = new Set(['127.0.0.1', 'localhost', '::1', '[::1]']);

export function resolveVoiceConfig(raw) {
  const cfg = raw && typeof raw === 'object' ? raw : {};
  const rawUrl = typeof cfg.voiceUrl === 'string' && cfg.voiceUrl.trim() ? cfg.voiceUrl.trim() : DEFAULT_VOICE_URL;
  let url;
  try {
    url = new URL(rawUrl);
  } catch {
    throw new Error('voiceUrl ist keine gültige URL');
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') {
    throw new Error('voiceUrl muss http oder https nutzen');
  }
  if (!LOOPBACK_HOSTS.has(url.hostname)) {
    throw new Error('voiceUrl muss auf die lokale Loopback-Adresse zeigen');
  }
  if (url.username || url.password) {
    throw new Error('voiceUrl darf keine Zugangsdaten enthalten');
  }
  const token = String(cfg.voiceToken || cfg.token || '').trim();
  if (token.length < 16) {
    throw new Error('Kein lokales Voice-Token in ui-config.js (token oder voiceToken)');
  }
  return { voiceUrl: url.origin, token };
}

/** Incremental SSE parser (event:/data: lines, \n or \r\n, multi-line data, comments). */
export function createSseParser() {
  let buffer = '';
  let eventName = '';
  let dataLines = [];

  function dispatch(out) {
    if (!dataLines.length) {
      eventName = '';
      return;
    }
    const raw = dataLines.join('\n');
    const name = eventName;
    dataLines = [];
    eventName = '';
    let data = raw;
    try {
      data = JSON.parse(raw);
    } catch {
      data = raw;
    }
    if (data && typeof data === 'object' && !Array.isArray(data)) {
      const event = { ...data };
      if (!event.type && name) event.type = name;
      out.push(event);
    } else {
      out.push({ type: name || 'message', data });
    }
  }

  return {
    push(chunk) {
      buffer += String(chunk ?? '');
      const out = [];
      let idx;
      while ((idx = buffer.indexOf('\n')) !== -1) {
        let line = buffer.slice(0, idx);
        buffer = buffer.slice(idx + 1);
        if (line.endsWith('\r')) line = line.slice(0, -1);
        if (line === '') {
          dispatch(out);
          continue;
        }
        if (line.startsWith(':')) continue;
        const colon = line.indexOf(':');
        const field = colon === -1 ? line : line.slice(0, colon);
        let value = colon === -1 ? '' : line.slice(colon + 1);
        if (value.startsWith(' ')) value = value.slice(1);
        if (field === 'event') eventName = value;
        else if (field === 'data') dataLines.push(value);
      }
      return out;
    },
    reset() {
      buffer = '';
      eventName = '';
      dataLines = [];
    },
  };
}

/** Applies one engine event to the last known status snapshot. */
export function voiceEventToState(current, event) {
  if (!event || typeof event !== 'object') return current;
  if (event.type === 'voice.snapshot') {
    return event.data && typeof event.data === 'object' ? { ...event.data } : current;
  }
  if (!current || typeof current !== 'object') return current;
  if (event.type === 'voice.state') {
    const d = event.data || {};
    return {
      ...current,
      state: d.state ?? current.state,
      detail: d.detail ?? current.detail ?? '',
      mode: d.mode ?? current.mode,
      listen_mode: d.listenMode ?? current.listen_mode,
      turn_id: d.turnId ?? current.turn_id ?? null,
      capturing: typeof d.capturing === 'boolean' ? d.capturing : current.capturing,
    };
  }
  if (event.type === 'voice.mode') {
    const d = event.data || {};
    return { ...current, mode: d.mode ?? current.mode };
  }
  if (event.type === 'voice.muted') {
    const d = event.data || {};
    if (typeof d.muted === 'boolean') return { ...current, muted: d.muted };
    return current;
  }
  if (event.type === 'voice.settings') {
    const d = event.data || {};
    const next = { ...current };
    if (d.settings && typeof d.settings === 'object') {
      next.settings = { ...(current.settings || {}), ...d.settings };
      for (const key of ['hands_free', 'wake_word', 'muted', 'volume', 'tts_speed', 'followup_ms', 'wake_word', 'wake_engine', 'wake_sensitivity', 'voice_id_enabled', 'voice_id_threshold', 'voice_profile', 'performance_profile']) {
        if (d.settings[key] !== undefined) next[key] = d.settings[key];
      }
      if (Array.isArray(d.settings.wake_phrases)) next.wake_phrases = d.settings.wake_phrases;
    }
    if (typeof d.restartRequired === 'boolean') next.restart_required = d.restartRequired;
    return next;
  }
  if (event.type === 'voice.voiceid') {
    const d = event.data || {};
    const next = { ...current };
    if (d.voiceId && typeof d.voiceId === 'object') next.voice_id = { ...(current.voice_id || {}), ...d.voiceId };
    if (d.status && typeof d.status === 'object' && (d.status.enrolled !== undefined || d.status.available !== undefined || d.status.enabled !== undefined)) {
      next.voice_id = { ...(current.voice_id || {}), ...d.status };
    }
    if (d.status && typeof d.status === 'object' && d.status.voice_id) {
      next.voice_id = { ...(current.voice_id || {}), ...d.status.voice_id };
    }
    if (d.enrolled !== undefined || d.action === 'delete' || d.action === 'enroll') {
      next.voice_id = { ...(next.voice_id || {}), ...(typeof d.enrolled === 'boolean' ? { enrolled: d.enrolled } : {}) };
    }
    return next;
  }
  if (event.type === 'voice.wake') {
    const d = event.data || {};
    if (typeof d.enabled === 'boolean') return { ...current, wake_word: d.enabled };
    if (typeof d.wake_word === 'boolean') return { ...current, wake_word: d.wake_word };
    return current;
  }
  if (event.type === 'voice.turn') {
    const d = event.data || {};
    if (typeof d.outcome === 'string') {
      return { ...current, last_outcome: d.outcome, last_turn_id: d.turnId ?? current.last_turn_id ?? null };
    }
    return current;
  }
  if (event.type === 'voice.metrics') {
    const d = event.data || {};
    const recent = Array.isArray(current.recent_metrics) ? current.recent_metrics.slice(-19) : [];
    return { ...current, last_metrics: d, recent_metrics: [...recent, d] };
  }
  if (event.type === 'voice.audio') {
    return { ...current, audio: event.data || null };
  }
  if (event.type === 'voice.turn') {
    return { ...current, last_turn: event.data || null };
  }
  return current;
}

function defaultNow() {
  if (typeof performance !== 'undefined' && typeof performance.now === 'function') return performance.now();
  return Date.now();
}

function combineSignals(mainSignal, timeoutMs) {
  const timeoutCtrl = new AbortController();
  const timer = setTimeout(() => timeoutCtrl.abort(), timeoutMs);
  if (timer && typeof timer.unref === 'function') timer.unref();
  let signal = timeoutCtrl.signal;
  if (mainSignal) {
    if (typeof AbortSignal !== 'undefined' && typeof AbortSignal.any === 'function') {
      signal = AbortSignal.any([mainSignal, timeoutCtrl.signal]);
    } else {
      if (mainSignal.aborted) timeoutCtrl.abort();
      mainSignal.addEventListener('abort', () => timeoutCtrl.abort(), { once: true });
      signal = timeoutCtrl.signal;
    }
  }
  return { signal, cancel: () => clearTimeout(timer) };
}

const sleep = null; // intentionally unused: reconnect uses timers with cleanup

export function createVoiceBridge(options = {}) {
  const {
    getRawConfig,
    fetchImpl,
    onConnection,
    onSnapshot,
    onState,
    onAudio,
    onEvent,
    onMetrics,
    onError,
    now = defaultNow,
  } = options;
  const fetchFn = fetchImpl || ((...args) => fetch(...args));

  let stopped = true;
  let paused = false;
  let generation = 0;
  let controller = null;
  let retryTimer = null;
  let failures = 0;
  let connection = 'disconnected';
  let lastError = null;
  let lastHealth = null;
  let status = null;
  let lastAudio = null;
  let lastMetrics = null;
  let eventCount = 0;
  let lastEventAt = null;
  let revision = 0;
  let bound = null;

  function readConfig() {
    try {
      const raw = typeof getRawConfig === 'function'
        ? getRawConfig()
        : (typeof window !== 'undefined' ? window.__FERRUM_CONFIG__ : null);
      return resolveVoiceConfig(raw);
    } catch (err) {
      throw err instanceof Error ? err : new Error(String(err));
    }
  }

  function setConnection(next, errorMessage = null) {
    connection = next;
    lastError = errorMessage;
    if (!bound) {
      try {
        bound = readConfig();
      } catch {
        bound = null;
      }
    }
    onConnection?.({
      connection,
      connected: connection === 'connected',
      status,
      health: lastHealth,
      error: lastError,
      config: bound ? { voiceUrl: bound.voiceUrl, hasToken: true } : null,
    });
  }

  function clearRetry() {
    if (retryTimer != null) {
      clearTimeout(retryTimer);
      retryTimer = null;
    }
  }

  function scheduleReconnect() {
    if (stopped || paused) return;
    clearRetry();
    const delay = Math.min(15000, 750 * 2 ** Math.min(5, failures));
    retryTimer = setTimeout(() => {
      retryTimer = null;
      if (!stopped && !paused) connect();
    }, delay);
    if (retryTimer && typeof retryTimer.unref === 'function') retryTimer.unref();
  }

  function handleEvent(ev) {
    if (!ev || typeof ev !== 'object') return;
    eventCount += 1;
    revision += 1;
    lastEventAt = now();
    if (ev.type === 'voice.audio') {
      lastAudio = { ...(ev.data || {}), receivedAt: now() };
      onAudio?.(lastAudio);
    } else if (ev.type === 'voice.metrics') {
      lastMetrics = ev.data || null;
      status = voiceEventToState(status, ev);
      onMetrics?.(lastMetrics);
    } else if (ev.type === 'voice.snapshot') {
      status = voiceEventToState(status, ev);
      onSnapshot?.(status);
    } else {
      const previousState = status?.state;
      const nextStatus = voiceEventToState(status, ev);
      const changed = nextStatus !== status;
      status = nextStatus;
      if (ev.type === 'voice.state') {
        // Also forward detail-only changes (e.g. idle -> idle with new detail).
        onState?.(status?.state, ev.data || {}, status, previousState);
      }
      if (ev.type === 'voice.error') {
        onError?.({ ...(ev.data || {}), source: 'engine' });
      }
      // For non-state events that did change status (mode/wake), refresh listeners.
      if (changed && ev.type !== 'voice.state' && ev.type !== 'voice.error') {
        onSnapshot?.(status);
      }
    }
    onEvent?.(ev);
  }

  async function connect() {
    if (stopped || paused) return;
    const gen = ++generation;
    clearRetry();
    try {
      controller?.abort();
    } catch { /* ignore */ }
    controller = new AbortController();
    const signal = controller.signal;

    let config;
    try {
      config = readConfig();
      bound = config;
    } catch (err) {
      failures += 1;
      setConnection('disconnected', err.message);
      scheduleReconnect();
      return;
    }

    setConnection(failures > 0 ? 'connecting' : 'connecting', null);
    const base = config.voiceUrl;
    const auth = { Authorization: `Bearer ${config.token}` };

    try {
      // 1) health + status snapshot (short timeout, independent of SSE)
      const healthProbe = combineSignals(signal, 3000);
      let healthRes;
      try {
        healthRes = await fetchFn(`${base}/health`, {
          method: 'GET',
          headers: { ...auth, Accept: 'application/json' },
          signal: healthProbe.signal,
          cache: 'no-store',
        });
      } finally {
        healthProbe.cancel();
      }
      if (gen !== generation || stopped) return;
      if (!healthRes.ok) throw new Error(`Health HTTP ${healthRes.status}`);
      const health = await healthRes.json();
      if (gen !== generation || stopped) return;
      if (health?.service !== 'ferrum-voice') throw new Error('Dienst ist nicht ferrum-voice');
      lastHealth = health;

      const statusProbe = combineSignals(signal, 3000);
      let statusRes;
      try {
        statusRes = await fetchFn(`${base}/v1/voice/status`, {
          method: 'GET',
          headers: { ...auth, Accept: 'application/json' },
          signal: statusProbe.signal,
          cache: 'no-store',
        });
      } finally {
        statusProbe.cancel();
      }
      if (gen !== generation || stopped) return;
      if (statusRes.ok) {
        const snapshot = await statusRes.json();
        if (gen !== generation || stopped) return;
        status = voiceEventToState(status, { type: 'voice.snapshot', data: snapshot });
        onSnapshot?.(status);
      }

      // 2) SSE stream
      let sseRes;
      try {
        sseRes = await fetchFn(`${base}/v1/voice/events`, {
          method: 'GET',
          headers: { ...auth, Accept: 'text/event-stream' },
          signal,
          cache: 'no-store',
        });
      } catch (err) {
        if (err?.name === 'AbortError' && (stopped || gen !== generation || paused)) return;
        throw err;
      }
      if (gen !== generation || stopped) return;
      if (!sseRes.ok) throw new Error(`SSE HTTP ${sseRes.status}`);
      if (!sseRes.body || typeof sseRes.body.getReader !== 'function') throw new Error('SSE-Stream nicht verfügbar');

      failures = 0;
      setConnection('connected', null);
      const reader = sseRes.body.getReader();
      const decoder = new TextDecoder();
      const parser = createSseParser();
      while (!stopped && !paused && gen === generation) {
        const { value, done } = await reader.read();
        if (done) break;
        const text = decoder.decode(value, { stream: true });
        for (const ev of parser.push(text)) handleEvent(ev);
      }
      if (stopped || paused || gen !== generation) {
        try { await reader.cancel(); } catch { /* ignore */ }
        return;
      }
      throw new Error('SSE-Verbindung beendet');
    } catch (err) {
      if (stopped || paused || gen !== generation) return;
      if (err?.name === 'AbortError' && (stopped || paused || gen !== generation)) return;
      failures += 1;
      setConnection('disconnected', err?.message || String(err));
      scheduleReconnect();
    }
  }

  function start() {
    if (!stopped) return;
    stopped = false;
    paused = false;
    failures = 0;
    connect();
  }

  function stop() {
    stopped = true;
    generation += 1;
    clearRetry();
    try { controller?.abort(); } catch { /* ignore */ }
    controller = null;
    setConnection('disconnected', null);
  }

  function setPaused(nextPaused) {
    const value = !!nextPaused;
    if (paused === value) return;
    paused = value;
    if (paused) {
      generation += 1;
      clearRetry();
      try { controller?.abort(); } catch { /* ignore */ }
      controller = null;
      setConnection('disconnected', 'pausiert (Tab verborgen)');
    } else if (!stopped) {
      failures = 0;
      connect();
    }
  }

  async function requestJson(method, path, body, timeoutMs = 5000) {
    const config = bound || readConfig();
    bound = config;
    const probe = combineSignals(null, timeoutMs);
    try {
      const res = await fetchFn(`${config.voiceUrl}${path}`, {
        method,
        headers: {
          Authorization: `Bearer ${config.token}`,
          Accept: 'application/json',
          ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
        },
        body: body !== undefined ? JSON.stringify(body) : undefined,
        signal: probe.signal,
        cache: 'no-store',
      });
      const json = await res.json().catch(() => ({}));
      if (!res.ok) {
        const detail = json?.error?.message || `HTTP ${res.status}`;
        const error = new Error(detail);
        error.code = json?.error?.code || `http_${res.status}`;
        throw error;
      }
      return json;
    } finally {
      probe.cancel();
    }
  }

  function adoptStatus(ack) {
    if (ack?.status && typeof ack.status === 'object') {
      status = voiceEventToState(status, { type: 'voice.snapshot', data: ack.status });
      onSnapshot?.(status);
      return ack.status;
    }
    return null;
  }

  async function command(path, body) {
    try {
      const ack = await requestJson('POST', path, body ?? {});
      adoptStatus(ack);
      return ack;
    } catch (err) {
      onError?.({
        code: err?.code || 'client_command_failed',
        message: err?.message || String(err),
        context: path,
        source: 'client',
      });
      throw err;
    }
  }

  return {
    start,
    stop,
    setPaused,
    reconnect() {
      if (stopped || paused) return;
      failures = 0;
      connect();
    },
    ptt(pressed) {
      return command('/v1/voice/ptt', { pressed: !!pressed });
    },
    interrupt() {
      return command('/v1/voice/interrupt', {});
    },
    setMode(mode) {
      return command('/v1/voice/mode', { mode: String(mode) });
    },
    setHandsFree(enabled) {
      return command('/v1/voice/listen', { enabled: !!enabled });
    },
    setWakeWord(enabled) {
      return command('/v1/voice/wake', { enabled: !!enabled });
    },
    setMuted(muted) {
      return command('/v1/voice/mute', { muted: !!muted });
    },
    async fetchSettings() {
      try {
        const res = await requestJson('GET', '/v1/voice/settings', undefined, 5000);
        if (res?.settings && status) {
          status = voiceEventToState(status, { type: 'voice.settings', data: { settings: res.settings } });
          onSnapshot?.(status);
        }
        return res;
      } catch (err) {
        onError?.({
          code: err?.code || 'settings_failed',
          message: err?.message || String(err),
          context: '/v1/voice/settings',
          source: 'client',
        });
        throw err;
      }
    },
    async updateSettings(patch) {
      const ack = await command('/v1/voice/settings', patch ?? {});
      if (ack?.settings && typeof ack.settings === 'object') {
        status = voiceEventToState(status, { type: 'voice.settings', data: { settings: ack.settings, restartRequired: ack.restartRequired === true } });
        onSnapshot?.(status);
      }
      return ack;
    },
    async fetchVoiceId() {
      try {
        const res = await requestJson('GET', '/v1/voice/voiceid', undefined, 5000);
        if (res?.voiceId && status) {
          status = { ...status, voice_id: { ...(status.voice_id || {}), ...res.voiceId } };
          onSnapshot?.(status);
        }
        return res;
      } catch (err) {
        onError?.({
          code: err?.code || 'voiceid_failed',
          message: err?.message || String(err),
          context: '/v1/voice/voiceid',
          source: 'client',
        });
        throw err;
      }
    },
    enrollVoiceId(durationMs = 6000) {
      return command('/v1/voice/voiceid/enroll', { durationMs });
    },
    /** V04C: enrollment with the explicit consent flag required by the API. */
    enrollVoiceIdConsent(durationMs = 6000, consent = false) {
      return command('/v1/voice/voiceid/enroll', { durationMs, consent: !!consent });
    },
    async fetchPerformance() {
      const res = await requestJson('GET', '/v1/voice/performance', undefined, 5000);
      if (res?.performance && status) {
        status = { ...status, performance: res.performance, turn_count: res.turnCount ?? status.turn_count };
        onSnapshot?.(status);
      }
      return res;
    },
    deleteVoiceId() {
      return command('/v1/voice/voiceid/delete', {});
    },
    async fetchDevices() {
      try {
        return await requestJson('GET', '/v1/voice/devices', undefined, 5000);
      } catch (err) {
        onError?.({
          code: err?.code || 'devices_failed',
          message: err?.message || String(err),
          context: '/v1/voice/devices',
          source: 'client',
        });
        throw err;
      }
    },
    latestAudioFrame() {
      return lastAudio;
    },
    getSnapshot(nowMs = now()) {
      return {
        connected: connection === 'connected',
        connection,
        paused,
        status,
        health: lastHealth,
        lastAudio,
        lastAudioAgeMs: lastAudio && Number.isFinite(lastAudio.receivedAt) ? Math.max(0, nowMs - lastAudio.receivedAt) : null,
        lastMetrics,
        eventCount,
        lastEventAt,
        lastError,
        revision,
        config: bound ? { voiceUrl: bound.voiceUrl, hasToken: true } : null,
      };
    },
  };
}
