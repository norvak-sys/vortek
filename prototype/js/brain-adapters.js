// FERRUM E01-A · pluggable brain connection layer
// Demo brain, Evolution Gateway (OpenAI-compatible) and JARVIS (via gateway
// /v1/jarvis/*) implement the same small adapter surface for free-text turns.

import { makeTurnId, validateEnvelope } from './contract.js';

export function createDemoAdapter({ brain }) {
  return {
    id: 'demo',
    label: 'DEMO-BRAIN',
    kind: 'demo',
    live: false,
    available: () => true,
    capabilities: ['deterministic', 'approval', 'telemetry.verify', 'tour'],
    respond: (text) => brain.respond(text),
  };
}

export function createGatewayChatAdapter({ getClient, isAvailable, getModel, systemPrompt }) {
  return {
    id: 'gateway',
    label: 'GATEWAY',
    kind: 'gateway',
    live: true,
    available: () => !!getClient() && isAvailable(),
    capabilities: ['chat.completions', 'streaming', 'cancel', 'models.list'],
    async ask(text, { history = [], signal, onDelta } = {}) {
      const client = getClient();
      if (!client) throw new Error('Gateway ist nicht konfiguriert');
      const messages = [
        { role: 'system', content: systemPrompt },
        ...history.slice(-8),
        { role: 'user', content: text },
      ];
      const result = await client.stream(messages, {
        model: getModel(),
        signal,
        timeoutMs: 60000,
        onDelta,
      });
      return { text: result.content, provider: result.provider, done: result.done };
    },
  };
}

export function createJarvisAdapter({ getClient, isAvailable }) {
  return {
    id: 'jarvis',
    label: 'JARVIS',
    kind: 'jarvis',
    live: true,
    available: () => !!getClient() && isAvailable(),
    capabilities: [
      'jarvis.awareness', 'jarvis.deterministic', 'jarvis.local-chat',
      'jarvis.stream', 'jarvis.cancel', 'jarvis.telemetry', 'jarvis.modes',
    ],
    async status() {
      const client = getClient();
      if (!client) throw new Error('Gateway ist nicht konfiguriert');
      return client.getJson('/v1/jarvis/status');
    },
    async capabilitiesInfo() {
      const client = getClient();
      if (!client) throw new Error('Gateway ist nicht konfiguriert');
      return client.getJson('/v1/jarvis/capabilities');
    },
    async diagnostics() {
      const client = getClient();
      if (!client) throw new Error('Gateway ist nicht konfiguriert');
      return client.getJson('/v1/jarvis/diagnostics');
    },
    async telemetry() {
      const client = getClient();
      if (!client) throw new Error('Gateway ist nicht konfiguriert');
      return client.getJson('/v1/jarvis/telemetry');
    },
    async setMode(mode) {
      const client = getClient();
      if (!client) throw new Error('Gateway ist nicht konfiguriert');
      return client.postJson('/v1/jarvis/mode', { mode });
    },
    async setModel(model) {
      const client = getClient();
      if (!client) throw new Error('Gateway ist nicht konfiguriert');
      return client.postJson('/v1/jarvis/model', { model });
    },
    async preview(text) {
      const result = await getClient().postJson('/v1/jarvis/ask', { text, preview:true });
      if (!result?.data?.fields?.path) throw new Error('Modellwahl nicht verfügbar');
      return result.data.fields;
    },
    async cancel(target) {
      const client = getClient();
      if (!client) throw new Error('Gateway ist nicht konfiguriert');
      return client.postJson('/v1/jarvis/cancel', { target });
    },
    async ask(text, { signal, onEvent, external = false, voice = false, requestId = makeTurnId('jarvis') } = {}) {
      const client = getClient();
      if (!client) throw new Error('Gateway ist nicht konfiguriert');
      let error = null;
      let done = false;
      const events = [];
      await client.sse(
        '/v1/jarvis/ask',
        { text, requestId, external, voice },
        {
          signal,
          timeoutMs: 130000,
          onEvent: (value) => {
            const check = validateEnvelope(value);
            if (!check.ok || value.id !== requestId || value.source !== 'evolution-gateway'
                || !['assistant.state','assistant.delta','assistant.done','assistant.error'].includes(value.type)
                || (value.type === 'assistant.delta' && typeof value.data.text !== 'string')
                || done || error) {
              throw new Error('Ungültige oder fremde Stream-Nachricht.');
            }
            events.push(value);
            if (value.type === 'assistant.error') {
              error = Object.assign(new Error(value.data.message || 'JARVIS-Fehler'), {
                code: value.data.code,
                retryable: value.data.retryable,
              });
            }
            if (value.type === 'assistant.done') done = true;
            onEvent?.(value);
          },
        },
      );
      if (error) throw error;
      if (!done) throw new Error('Antwort ohne Abschluss verworfen.');
      return { id: requestId, events, done };
    },
  };
}

/**
 * Picks the adapter for free-text turns. `preferred` is 'auto', 'jarvis',
 * 'gateway' or 'demo'. Never redirect an explicit choice to a different provider.
 */
export function createBrainRouter({ adapters, getPreferred }) {
  const byId = new Map(adapters.map((adapter) => [adapter.id, adapter]));

  function freeTextAdapter() {
    const preferred = getPreferred();
    const order = preferred === 'auto' ? ['jarvis', 'gateway', 'demo'] : [preferred];
    for (const id of order) {
      const adapter = byId.get(id);
      if (adapter && adapter.available()) return adapter;
    }
    return byId.get('demo');
  }

  function freeTextAvailable() {
    return freeTextAdapter().id !== 'demo';
  }

  return {
    adapters: byId,
    freeTextAdapter,
    freeTextAvailable,
    list: () => adapters.map((adapter) => ({
      id: adapter.id,
      label: adapter.label,
      kind: adapter.kind,
      live: adapter.live,
      available: adapter.available(),
      capabilities: [...adapter.capabilities],
    })),
  };
}
