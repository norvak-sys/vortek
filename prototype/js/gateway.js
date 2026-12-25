// FERRUM U04 · local gateway client
// Reads the runtime config from ./config.json (outside the repository), never
// puts the token in a URL, and supports non-streaming and SSE requests.

const DEFAULT_TIMEOUT_MS = 30000;

export async function loadGatewayConfig() {
  let raw = window.__FERRUM_CONFIG__;
  if (window.__FERRUM_EMBEDDED__ && (!raw || typeof raw !== 'object' || !raw.gatewayUrl)) {
    const entry = location.hash.slice(1) || sessionStorage.getItem('brain-entry');
    history.replaceState(null, '', location.pathname);
    if (!/^[a-f0-9]{64}$/.test(entry)) throw new Error('Bitte über Start-Brain öffnen.');
    const res = await fetch('/brain/connect', {
      method: 'POST', headers: { 'X-Ferrum-Entry': entry }, cache: 'no-store', redirect: 'error',
    });
    if (!res.ok) throw new Error('Lokale Sitzung abgelaufen.');
    raw = await res.json();
    sessionStorage.setItem('brain-entry', entry);
  }
  if (!raw || typeof raw !== 'object') {
    throw new Error('ui-config.js fehlt oder ist leer');
  }
  const rawUrl = String(raw.gatewayUrl || '').trim();
  if (!rawUrl) throw new Error('gatewayUrl fehlt in ui-config.js');
  const url = rawUrl.startsWith('/')
    ? new URL(rawUrl, window.location.origin)
    : new URL(rawUrl);
  if (rawUrl.startsWith('/')) {
    if (url.origin !== window.location.origin) throw new Error('Gateway-Pfad muss same-origin sein');
  } else if (url.protocol !== 'http:' || url.hostname !== '127.0.0.1') {
    throw new Error('Gateway-URL muss http://127.0.0.1 sein');
  }
  if (typeof raw.token !== 'string' || raw.token.length < 16) {
    throw new Error('Token fehlt oder ist zu kurz');
  }
  return {
    gatewayUrl: url.href.replace(/\/+$/, ''),
    token: raw.token,
    brain: raw.brain === true,
    model: typeof raw.model === 'string' && raw.model.trim() ? raw.model.trim() : 'ferrum-mock-1',
    requestTimeoutMs: Number(raw.requestTimeoutMs) > 0 ? Number(raw.requestTimeoutMs) : DEFAULT_TIMEOUT_MS,
    configPath: typeof raw.configPath === 'string' && raw.configPath ? raw.configPath : './ui-config.js',
    voiceUrl: typeof raw.voiceUrl === 'string' && raw.voiceUrl.trim() ? raw.voiceUrl.trim() : null,
    voiceToken: typeof raw.voiceToken === 'string' && raw.voiceToken.trim() ? raw.voiceToken.trim() : null,
  };
}

export function createGatewayClient(config) {
  const base = config.gatewayUrl;

  async function request(path, {
    method = 'GET',
    token = config.token,
    body,
    signal,
    timeoutMs = config.requestTimeoutMs,
  } = {}) {
    // Keep both the caller's abort signal and the timeout bound to the whole
    // response body, not only until the headers arrive.
    const timeoutSignal = AbortSignal.timeout(timeoutMs);
    const requestSignal = signal ? AbortSignal.any([signal, timeoutSignal]) : timeoutSignal;
    const headers = { Accept: 'application/json' };
    if (token) headers.Authorization = `Bearer ${token}`;
    if (body !== undefined) headers['Content-Type'] = 'application/json';
    const response = await fetch(`${base}${path}`, {
      redirect: 'error', cache: 'no-store',
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: requestSignal,
      cache: 'no-store',
      credentials: 'same-origin',
      mode: 'cors',
    });
    if (!response.ok) {
      const text = await response.text();
      const error = new Error(`HTTP ${response.status}: ${text.slice(0, 300)}`);
      error.status = response.status;
      error.body = text;
      throw error;
    }
    return response;
  }

  async function health({ token = config.token, timeoutMs = 3000 } = {}) {
    const response = await request('/health', { token, timeoutMs });
    return response.json();
  }

  async function complete(messages, {
    model = config.model,
    token = config.token,
    signal,
    timeoutMs = config.requestTimeoutMs,
  } = {}) {
    const response = await request('/v1/chat/completions', {
      method: 'POST',
      token,
      signal,
      timeoutMs,
      body: { model, messages, stream: false },
    });
    const data = await response.json();
    let content = data?.choices?.[0]?.message?.content;
    if (Array.isArray(content)) {
      content = content.map((part) => (typeof part === 'string' ? part : part?.text || '')).join('');
    }
    if (typeof content !== 'string' || !content.trim()) {
      throw new Error('Antwort ohne Textinhalt');
    }
    return {
      content: content.trim(),
      provider: response.headers.get('x-ferrum-provider'),
      data,
    };
  }

  async function stream(messages, {
    model = config.model,
    token = config.token,
    signal,
    timeoutMs = config.requestTimeoutMs,
    onDelta,
  } = {}) {
    const response = await request('/v1/chat/completions', {
      method: 'POST',
      token,
      signal,
      timeoutMs,
      body: { model, messages, stream: true },
    });
    if (!response.body) throw new Error('Streaming-Antwort ohne Body');
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = '';
    let content = '';
    let done = false;
    const events = [];

    const consume = (block) => {
      for (const line of block.split('\n')) {
        const trimmed = line.trim();
        if (!trimmed.startsWith('data:')) continue;
        const payload = trimmed.slice(5).trim();
        if (!payload) continue;
        if (payload === '[DONE]') {
          done = true;
          continue;
        }
        let event;
        try {
          event = JSON.parse(payload);
        } catch {
          continue;
        }
        events.push(event);
        const delta = event?.choices?.[0]?.delta?.content;
        if (typeof delta === 'string' && delta) {
          content += delta;
          onDelta?.(delta, content);
        }
      }
    };

    while (!done) {
      const { value, done: finished } = await reader.read();
      if (finished) break;
      buffer += decoder.decode(value, { stream: true });
      let boundary = buffer.indexOf('\n\n');
      while (boundary >= 0) {
        const block = buffer.slice(0, boundary);
        buffer = buffer.slice(boundary + 2);
        consume(block);
        boundary = buffer.indexOf('\n\n');
      }
    }
    buffer += decoder.decode();
    if (buffer.trim()) consume(buffer);
    return {
      content: content.trim(),
      events,
      done,
      provider: response.headers.get('x-ferrum-provider'),
    };
  }

  async function getJson(path, {
    token = config.token,
    timeoutMs = config.requestTimeoutMs,
    signal,
  } = {}) {
    const response = await request(path, { token, timeoutMs, signal });
    return response.json();
  }

  async function postJson(path, body, {
    token = config.token,
    timeoutMs = config.requestTimeoutMs,
    signal,
  } = {}) {
    const response = await request(path, {
      method: 'POST',
      token,
      body,
      timeoutMs,
      signal,
    });
    return response.json();
  }

  /** Reads a Server-Sent Events response and forwards parsed JSON payloads. */
  async function sse(path, body, {
    token = config.token,
    signal,
    timeoutMs = config.requestTimeoutMs,
    onEvent,
  } = {}) {
    const response = await request(path, {
      method: 'POST',
      token,
      body,
      signal,
      timeoutMs,
    });
    if (!response.body) throw new Error('SSE-Antwort ohne Body');
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = '';
    const events = [];
    const consume = (block) => {
      for (const line of block.split('\n')) {
        const trimmed = line.trim();
        if (!trimmed.startsWith('data:')) continue;
        const payload = trimmed.slice(5).trim();
        if (!payload) continue;
        let value;
        try {
          value = JSON.parse(payload);
        } catch {
          throw new Error('Ungültiger SSE-Datenblock.');
        }
        events.push(value);
        onEvent?.(value);
      }
    };
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      let boundary = buffer.indexOf('\n\n');
      while (boundary >= 0) {
        consume(buffer.slice(0, boundary));
        buffer = buffer.slice(boundary + 2);
        boundary = buffer.indexOf('\n\n');
      }
    }
    if (buffer.trim()) consume(buffer);
    return { events };
  }

  return { config, health, complete, stream, request, getJson, postJson, sse };
}
