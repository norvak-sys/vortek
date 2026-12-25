(() => {
  "use strict";

  const TOKEN_KEY = "ferrum_v05b_voice_token";
  const $ = (id) => document.getElementById(id);

  const S = {
    token: "",
    status: null,
    devices: null,
    connected: false,
    engineDown: false,
    pollFails: 0,
    authBlocked: false,
    sseAbort: null,
    sseRetryTimer: null,
    sseDelay: 600,
    pollTimer: null,
    deviceTimer: null,
    peakTimer: null,
    started: false,
    lastError: null,
    lastErrorAt: 0,
    lastInterruptAt: 0,
    lastBargeAt: 0,
    recoveryActive: false,
    recoveryRecovered: false,
    recoveryAt: 0,
    recoveryDetail: "",
    pttDown: false,
    deviceBusy: false,
    echoBusy: false,
    lastStage: null,
    recentStages: [],
    events: [],
    localRecent: [],
    answerSegments: 0,
    voiceUi: {
      loaded: false,
      lastSig: "",
      profileSig: "",
      custom: [],
      buildingBuiltin: false,
      builtinCount: 0,
    },
    turn: {
      id: null,
      sttPhase: null,
      brainPhase: null,
      hasFirstDelta: false,
      deterministic: false,
      ttsStarted: false,
      answer: "",
      transcript: "",
    },
    mic: {
      db: null,
      pct: 0,
      peakPct: 0,
      holdPct: 0,
      bands: new Array(24).fill(0),
      source: null,
      live: false,
      mock: false,
      speech: false,
      vad: 0,
    },
  };

  function ApiError(code, message, retryable) {
    this.name = "ApiError";
    this.code = code;
    this.message = message;
    this.retryable = !!retryable;
  }
  ApiError.prototype = Object.create(Error.prototype);

  function text(el, value) {
    if (el) el.textContent = value == null ? "" : String(value);
  }
  function clamp(v, lo, hi) {
    return Math.min(hi, Math.max(lo, v));
  }
  function nowLabel(ms) {
    const d = ms ? new Date(ms) : new Date();
    return d.toLocaleTimeString("de-DE", { hour12: false });
  }
  function fmtMs(v) {
    if (v == null || !Number.isFinite(Number(v))) return "–";
    const n = Number(v);
    if (n >= 1000) return (n / 1000).toFixed(2).replace(".", ",") + " s";
    return Math.round(n) + " ms";
  }
  function shortTurn(id) {
    if (!id) return "—";
    const s = String(id);
    return s.length > 14 ? s.slice(0, 6) + "…" + s.slice(-5) : s;
  }

  /* ------------------------------------------------------------------ TOKEN */
  function initToken() {
    try {
      const m = location.hash.match(/(?:^#|&)token=([^&]+)/);
      if (m && m[1]) {
        S.token = decodeURIComponent(m[1]);
        try { sessionStorage.setItem(TOKEN_KEY, S.token); } catch (_) {}
        history.replaceState(null, "", location.pathname + location.search);
      } else {
        try { S.token = sessionStorage.getItem(TOKEN_KEY) || ""; } catch (_) {}
      }
    } catch (_) {
      S.token = "";
    }
  }
  function showAuth(msg) {
    S.authBlocked = true;
    const overlay = $("authOverlay");
    if (msg) text($("authMessage"), msg);
    if (overlay) overlay.hidden = false;
    const inp = $("tokenInput");
    if (inp) setTimeout(() => inp.focus(), 30);
  }
  function hideAuth() {
    S.authBlocked = false;
    const overlay = $("authOverlay");
    if (overlay) overlay.hidden = true;
  }
  function saveToken(value) {
    const t = String(value || "").trim();
    if (!t) return;
    S.token = t;
    try { sessionStorage.setItem(TOKEN_KEY, t); } catch (_) {}
    hideAuth();
    S.engineDown = false;
    S.pollFails = 0;
    S.sseDelay = 600;
    if (S.sseRetryTimer) { clearTimeout(S.sseRetryTimer); S.sseRetryTimer = null; }
    boot();
  }

  /* ------------------------------------------------------------------ API + SSE */
  async function api(path, opts) {
    const o = opts || {};
    if (!S.token) {
      showAuth("Kein Token vorhanden. Bitte das lokale Voice-Token eingeben.");
      throw new ApiError("unauthorized", "Kein Token vorhanden", false);
    }
    const headers = { Authorization: "Bearer " + S.token };
    let body;
    if (o.body !== undefined) {
      headers["Content-Type"] = "application/json";
      body = JSON.stringify(o.body);
    }
    let res;
    try {
      res = await fetch(path, { method: o.method || "GET", headers, body, cache: "no-store", signal: o.signal });
    } catch (err) {
      if (err && err.name === "AbortError") throw err;
      throw new ApiError("engine_unreachable", "Voice Engine nicht erreichbar", true);
    }
    if (res.status === 401) {
      showAuth("Token fehlt oder ist ungültig. Bitte gültiges Token eingeben.");
      throw new ApiError("unauthorized", "Token ungültig", false);
    }
    let data = null;
    try { data = await res.json(); } catch (_) {}
    if (!res.ok) {
      const e = data && data.error ? data.error : {};
      throw new ApiError(e.code || "http_" + res.status, e.message || "HTTP " + res.status, !!e.retryable);
    }
    return data;
  }

  function setConnection(conn, label) {
    S.connected = conn === true;
    const badge = $("connBadge");
    if (badge) badge.dataset.conn = conn === true ? "connected" : (conn === "connecting" ? "connecting" : "disconnected");
    if (label) text($("connText"), label);
    else text($("connText"), conn === true ? "Live verbunden" : "SSE getrennt");
  }

  function scheduleSseReconnect() {
    if (S.sseRetryTimer || S.authBlocked || !S.token) return;
    const delay = S.sseDelay;
    S.sseDelay = Math.min(5000, Math.round(S.sseDelay * 1.6));
    S.sseRetryTimer = setTimeout(() => {
      S.sseRetryTimer = null;
      connectEvents();
    }, delay);
  }

  async function connectEvents() {
    if (S.authBlocked || !S.token) return;
    if (S.sseAbort) { try { S.sseAbort.abort(); } catch (_) {} }
    const ac = new AbortController();
    S.sseAbort = ac;
    try {
      const res = await fetch("/v1/voice/events", {
        method: "GET",
        headers: { Authorization: "Bearer " + S.token, Accept: "text/event-stream" },
        cache: "no-store",
        signal: ac.signal,
      });
      if (res.status === 401) {
        showAuth("Token fehlt oder ist ungültig. Bitte gültiges Token eingeben.");
        return;
      }
      if (!res.ok || !res.body) throw new Error("SSE HTTP " + res.status);
      S.sseDelay = 600;
      setConnection(true, "Live verbunden");
      const reader = res.body.getReader();
      const dec = new TextDecoder();
      let buf = "";
      for (;;) {
        const chunk = await reader.read();
        if (chunk.done) break;
        buf += dec.decode(chunk.value, { stream: true });
        let idx;
        while ((idx = buf.indexOf("\n\n")) >= 0) {
          const block = buf.slice(0, idx);
          buf = buf.slice(idx + 2);
          handleSseBlock(block);
        }
      }
      throw new Error("SSE beendet");
    } catch (err) {
      if (ac.signal && ac.signal.aborted) return;
      if (S.authBlocked) return;
      setConnection(false, S.engineDown ? "Engine nicht erreichbar" : "SSE getrennt – verbinde neu");
      scheduleSseReconnect();
    }
  }

  function handleSseBlock(block) {
    const lines = String(block).split(/\r?\n/);
    const dataLines = [];
    for (const line of lines) {
      if (line.startsWith("data:")) dataLines.push(line.slice(5).trimStart());
    }
    if (!dataLines.length) return;
    const raw = dataLines.join("\n");
    let ev;
    try { ev = JSON.parse(raw); } catch (_) { return; }
    if (!ev || !ev.type) return;
    if (ev.type === "voice.snapshot") {
      applyStatus(ev.data || {}, { snapshot: true });
      return;
    }
    handleEvent(ev);
  }

  async function pollStatus() {
    if (S.authBlocked || !S.token) return;
    try {
      const st = await api("/v1/voice/status");
      S.pollFails = 0;
      S.engineDown = false;
      if (st && typeof st === "object") applyStatus(st, { poll: true });
    } catch (err) {
      if (err && err.code === "unauthorized") return;
      S.pollFails += 1;
      if (S.pollFails >= 2) {
        S.engineDown = true;
        if (!S.connected) setConnection(false, "Engine nicht erreichbar");
        renderState();
        renderBadges();
      }
    }
  }

  /* ------------------------------------------------------------------ STATUS */
  function providerLabel(p) {
    if (!p || typeof p !== "object") return "–";
    const bits = [];
    if (p.provider) bits.push(p.provider);
    if (p.model) bits.push(p.model);
    if (p.mock) bits.push("Mock");
    return bits.join(" · ") || "–";
  }

  function normalizeComponents(st) {
    const out = [];
    const src = st && st.components;
    const known = {
      stt: "Spracherkennung (STT)",
      stt_worker: "STT-Sidecar (sherpa-onnx / Piper)",
      piper: "Piper-Sidecar",
      tts: "Sprachausgabe (TTS)",
      tts_worker: "TTS-Worker",
      worker: "Lokaler Sidecar",
      pocket: "Pocket-TTS-Worker",
      wake: "Wake-Worker",
      brain: "Antwortmodell (Brain)",
      ollama: "Ollama",
      gateway: "Gateway / J04SIG2",
      audio_input: "Audioeingang",
      audio_output: "Audioausgang",
      echo: "Echo-Schutz (AEC3)",
      voice_engine: "Voice Engine",
      engine: "Voice Engine",
    };
    const labelFor = (key, explicit) => explicit || known[key] || String(key).replace(/_/g, " ");
    function scalar(v) {
      return typeof v === "string" || typeof v === "number" ? String(v) : "";
    }
    if (src && typeof src === "object" && !Array.isArray(src)) {
      for (const [key, raw] of Object.entries(src)) {
        if (!raw || typeof raw !== "object") {
          out.push({ key, label: labelFor(key), ok: raw !== false, state: raw === false ? "fehler" : "ok", detail: scalar(raw), meta: "" });
          continue;
        }
        const worker = raw.worker && typeof raw.worker === "object" ? raw.worker : null;
        const probe = worker || raw;
        const alive = probe.alive !== undefined ? !!probe.alive : (raw.alive !== undefined ? !!raw.alive : undefined);
        const recovering = probe.recovering === true || raw.recovering === true || probe.status === "restarting" || raw.status === "restarting";
        let ok;
        if (raw.ok !== undefined) ok = !!raw.ok;
        else if (alive !== undefined) ok = alive && !recovering;
        else ok = true;
        const detailParts = [];
        for (const f of ["provider", "model", "voice", "device", "backend", "detail", "status", "note"]) {
          const s = scalar(raw[f]);
          if (s) detailParts.push(s);
        }
        if (worker) {
          const wd = scalar(worker.detail) || scalar(worker.status);
          if (wd) detailParts.push("Sidecar: " + wd);
        }
        const metaParts = [];
        const restarts = raw.restarts !== undefined ? raw.restarts : probe.restarts;
        if (restarts !== undefined && restarts !== null && Number(restarts) > 0) metaParts.push("Neustarts: " + restarts);
        const exitCode = raw.lastExitCode !== undefined ? raw.lastExitCode : probe.lastExitCode;
        if (exitCode !== undefined && exitCode !== null) metaParts.push("Exitcode: " + exitCode);
        const lastErr = scalar(raw.lastError) || scalar(probe.lastError);
        if (lastErr) metaParts.push("Letzter Fehler: " + lastErr);
        let stLabel;
        if (recovering) stLabel = "wiederherstellung";
        else if (!ok) stLabel = "fehler";
        else if (alive === false) stLabel = "ausgefallen";
        else stLabel = "ok";
        out.push({
          key,
          label: labelFor(key, scalar(raw.label)),
          ok,
          recovering,
          alive,
          state: stLabel,
          detail: detailParts.join(" · "),
          meta: metaParts.join(" · "),
        });
      }
      return out;
    }
    // Fallback if the engine status does not yet contain `components`.
    if (!st) return out;
    const push = (key, ok, detail, raw) => out.push({
      key, label: labelFor(key), ok: !!ok, state: ok ? "ok" : "fehler", detail: detail || "",
      meta: raw && raw.mock ? "Mock" : "",
    });
    if (st.stt) push("stt", !!providerLabel(st.stt), providerLabel(st.stt), st.stt);
    if (st.tts) push("tts", true, providerLabel(st.tts), st.tts);
    if (st.brain) push("brain", true, providerLabel(st.brain), st.brain);
    if (st.wake) push("wake", st.wake.available !== false, (st.wake.active || "") + (st.wake.model ? " · " + st.wake.model : ""), st.wake);
    if (st.input) {
      const liveOk = st.input.backend === "cpal-wasapi" ? !!st.input.live : true;
      push("audio_input", liveOk, (st.input.device || "–") + " · " + (st.input.backend || ""), st.input);
    }
    if (st.output) {
      const outOk = st.output.backend === "cpal-wasapi" ? !!st.output.live : true;
      push("audio_output", outOk, (st.output.device || "–") + " · " + (st.output.backend || ""), st.output);
    }
    return out;
  }

  function componentsSummary(st) {
    const comps = normalizeComponents(st);
    const failing = comps.filter((c) => !c.ok);
    const recovering = comps.filter((c) => c.recovering || c.state === "wiederherstellung");
    let healthy;
    if (st && typeof st.healthy === "boolean") healthy = st.healthy;
    else if (st && st.components) healthy = failing.length === 0;
    else healthy = true;
    return { comps, failing, recovering, healthy };
  }

  function deriveStage() {
    const st = S.status;
    const now = Date.now();
    if (S.engineDown) {
      return { key: "error", label: "Engine nicht erreichbar", detail: "Voice Engine antwortet nicht. Läuft der Starter? Die Oberfläche verbindet sich automatisch neu.", tone: "error" };
    }
    if (!st) {
      return { key: "ready", label: "Verbinde…", detail: "Warte auf Status der Voice Engine.", tone: "ready" };
    }
    const freshError = S.lastError && now - S.lastErrorAt < 9000;
    if (freshError) {
      const e = S.lastError;
      return {
        key: "error",
        label: "Fehler",
        detail: (e.context ? e.context + ": " : "") + (e.message || e.code || "Unbekannter Fehler") + (e.code ? " [" + e.code + "]" : ""),
        tone: "error",
      };
    }
    if (S.recoveryActive) {
      return { key: "recovery", label: "Wiederherstellung läuft", detail: S.recoveryDetail || "Worker oder Audiogerät wird neu aufgebaut.", tone: "recovery" };
    }
    if (S.recoveryRecovered && now - S.recoveryAt < 5000) {
      return { key: "recovery", label: "Wiederherstellung abgeschlossen", detail: S.recoveryDetail || "Komponente ist wieder bereit.", tone: "recovery" };
    }
    const cs = componentsSummary(st);
    const hardFailure = cs.failing.some((c) => !c.recovering && c.state !== "wiederherstellung");
    const componentRecovering = cs.recovering.length > 0;
    if (componentRecovering) {
      const names = cs.recovering.map((c) => c.label).join(", ");
      return { key: "recovery", label: "Wiederherstellung läuft", detail: names + " wird neu gestartet.", tone: "recovery" };
    }
    if (hardFailure || st.healthy === false) {
      const names = cs.failing.map((c) => c.label).join(", ");
      return {
        key: "error",
        label: "Komponente gestört",
        detail: names ? "Betroffen: " + names + ". Siehe Komponentenstatus." : "Die Engine meldet eine beeinträchtigte Komponente.",
        tone: "error",
      };
    }
    const turn = S.turn;
    switch (String(st.state || "idle")) {
      case "listening":
        return { key: "listening", label: "Hört zu", detail: st.detail || "Mikrofon ist aktiv.", tone: "listening" };
      case "thinking": {
        if (turn.id && turn.sttPhase === "start") {
          return { key: "stt", label: "Erkennt Sprache", detail: "Spracherkennung läuft…", tone: "stt" };
        }
        if (turn.id && (turn.hasFirstDelta || turn.deterministic || turn.ttsStarted || turn.answer)) {
          return { key: "answering", label: "Formuliert Antwort", detail: "Antworttext und Sprachausgabe werden erzeugt.", tone: "answering" };
        }
        if (turn.id && turn.brainPhase) {
          return { key: "thinking", label: "Denkt nach", detail: "Sprachmodell arbeitet…", tone: "thinking" };
        }
        return { key: "thinking", label: "Denkt nach", detail: st.detail || "Anfrage wird verarbeitet.", tone: "thinking" };
      }
      case "speaking":
        return { key: "speaking", label: "Spricht", detail: st.detail || "Sprachwiedergabe läuft.", tone: "speaking" };
      case "interrupted":
        return { key: "interrupted", label: "Unterbrochen", detail: st.detail || "Ausgabe gestoppt.", tone: "interrupted" };
      case "follow_up":
        return { key: "ready", label: "Bereit · Folgefrage", detail: st.detail || "Folgefrage möglich.", tone: "ready" };
      case "muted":
        return { key: "ready", label: "Stummgeschaltet", detail: st.detail || "Mikrofon ist stummgeschaltet.", tone: "ready" };
      case "offline":
        return { key: "ready", label: "Offline", detail: st.detail || "Offline-Modus aktiv.", tone: "ready" };
      case "gaming":
        return { key: "ready", label: "Gaming", detail: st.detail || "Gaming-Modus aktiv.", tone: "ready" };
      case "idle":
      default: {
        if (now - S.lastInterruptAt < 2500 || now - S.lastBargeAt < 1500) {
          return { key: "interrupted", label: "Unterbrochen", detail: "Ausgabe gestoppt – bereit für die nächste Frage.", tone: "interrupted" };
        }
        if (st.muted) return { key: "ready", label: "Stummgeschaltet", detail: st.detail || "Mikrofon ist stummgeschaltet.", tone: "ready" };
        return { key: "ready", label: "Bereit", detail: st.detail || "Bereit für die nächste Frage.", tone: "ready" };
      }
    }
  }

  function setStage(key) {
    document.body.dataset.stage = key;
    if (S.lastStage && S.lastStage !== key) {
      S.recentStages.unshift(S.lastStage);
      S.recentStages = S.recentStages.slice(0, 2);
    }
    S.lastStage = key;
    const rail = $("stageRail");
    if (!rail) return;
    for (const li of rail.querySelectorAll("li")) {
      const s = li.dataset.stage;
      li.classList.toggle("is-active", s === key);
      li.classList.toggle("is-recent", s !== key && S.recentStages.includes(s));
    }
  }

  function renderState() {
    const stg = deriveStage();
    setStage(stg.key);
    text($("stateLabel"), stg.label);
    text($("stateDetail"), stg.detail);
    $("heroPanel") && ($("heroPanel").dataset.tone = stg.tone);
  }

  function renderBadges() {
    const st = S.status;
    const cs = componentsSummary(st);
    const hb = $("healthBadge");
    let h = "unknown";
    let label = "Status —";
    if (S.engineDown) { h = "error"; label = "Engine offline"; }
    else if (st) {
      if (cs.healthy) { h = "ok"; label = "Komponenten ok"; }
      else if (cs.recovering.length || S.recoveryActive) { h = "degraded"; label = "Wiederherstellung"; }
      else { h = "error"; label = "Beeinträchtigt"; }
    }
    if (hb) hb.dataset.health = h;
    text($("healthText"), label);
    if (st) {
      const mode = String(st.mode || "normal");
      const extra = st.muted ? " · stumm" : "";
      text($("modeChip"), "Modus " + mode + extra);
    } else {
      text($("modeChip"), "Modus —");
    }
  }

  function outcomeInfo(outcome) {
    const o = String(outcome || "");
    if (!o) return { label: "—", cls: "" };
    if (o === "completed" || o === "clarify" || o === "stopped") return { label: o, cls: "ok" };
    if (o === "cancelled" || o === "wake_only") return { label: o, cls: "warn" };
    if (o === "rejected" || o === "ended") return { label: o, cls: "" };
    return { label: o, cls: "bad" };
  }

  function renderMetrics(m) {
    const last = m || (S.status ? S.status.last_metrics : null);
    if (!last) return;
    text($("mStt"), fmtMs(last.stt_ms));
    text($("mBrain"), fmtMs(last.brain_first_delta_ms));
    text($("mTtsFirst"), fmtMs(last.tts_first_frame_ms));
    text($("mFrames"), last.audio_frames != null ? String(last.audio_frames) : "–");
    text($("mAudioMs"), fmtMs(last.tts_audio_ms));
    text($("mTotal"), fmtMs(last.total_ms));
    const oi = outcomeInfo(last.outcome);
    const tag = $("metricsOutcome");
    if (tag) {
      tag.textContent = oi.label;
      tag.className = "tag" + (oi.cls ? " " + oi.cls : "");
    }
    const errEl = $("mError");
    if (errEl) {
      if (last.error) { errEl.hidden = false; text(errEl, "Letzter Fehler: " + last.error); }
      else { errEl.hidden = true; text(errEl, ""); }
    }
  }

  function renderRecentTurns() {
    const list = S.localRecent;
    const tbody = $("recentTurns");
    if (!tbody) return;
    const rows = list.slice(-10).reverse();
    tbody.textContent = "";
    if (!rows.length) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 6;
      td.className = "muted";
      td.textContent = "Noch keine Turns.";
      tr.appendChild(td);
      tbody.appendChild(tr);
      return;
    }
    for (const m of rows) {
      const tr = document.createElement("tr");
      const oi = outcomeInfo(m.outcome);
      tr.dataset.ok = oi.cls === "bad" ? "false" : "true";
      const cells = [
        shortTurn(m.turn_id),
        m.outcome || "—",
        fmtMs(m.stt_ms),
        fmtMs(m.brain_first_delta_ms),
        fmtMs(m.tts_first_frame_ms),
        fmtMs(m.total_ms),
      ];
      for (const c of cells) {
        const td = document.createElement("td");
        td.textContent = c;
        tr.appendChild(td);
      }
      if (m.error) tr.title = m.error;
      tbody.appendChild(tr);
    }
  }

  function renderComponents(st) {
    const list = $("componentsList");
    if (!list) return;
    const cs = componentsSummary(st);
    const activeTurnId = (st && st.turn_id) || S.turn.id;
    text($("turnTag"), activeTurnId ? "Turn " + shortTurn(activeTurnId) : "Turn —");
    const summary = $("compSummary");
    if (summary) {
      summary.textContent = cs.failing.length ? cs.failing.length + " gestört" : (cs.comps.length ? "alle ok" : "–");
      summary.className = "tag" + (cs.failing.length ? " bad" : (cs.comps.length ? " ok" : ""));
    }
    list.textContent = "";
    if (!cs.comps.length) {
      const p = document.createElement("p");
      p.className = "component-detail";
      p.style.padding = "10px 12px";
      p.textContent = "Kein Komponentenstatus verfügbar.";
      list.appendChild(p);
      return;
    }
    for (const c of cs.comps) {
      const row = document.createElement("div");
      row.className = "component";
      row.dataset.ok = c.ok ? "true" : "false";
      const dot = document.createElement("span");
      dot.className = "dot";
      const name = document.createElement("span");
      name.className = "component-name";
      name.textContent = c.label;
      const state = document.createElement("span");
      state.className = "component-state";
      state.textContent = c.state;
      row.appendChild(dot);
      row.appendChild(name);
      row.appendChild(state);
      if (c.detail) {
        const d = document.createElement("span");
        d.className = "component-detail";
        d.textContent = c.detail;
        row.appendChild(d);
      }
      if (c.meta) {
        const meta = document.createElement("span");
        meta.className = "component-meta";
        meta.textContent = c.meta;
        row.appendChild(meta);
      }
      list.appendChild(row);
    }
    const diag = $("diagPath");
    if (diag) {
      const p = st && (st.diagLogPath || st.diag_log_path);
      if (p) { diag.hidden = false; text(diag, "Diagnoseprotokoll: " + p); }
      else { diag.hidden = true; }
    }
  }

  function renderVoiceInfo(st) {
    if (!st) return;
    const brain = st.brain || {};
    const tts = st.tts || {};
    const stt = st.stt || {};
    const perf = st.performance || {};
    const settings = st.settings || {};
    const persisted = settings.persisted || {};
    text($("kvBrain"), (brain.provider || "–") + " · " + (brain.model || "–") + (brain.mock ? " · Mock" : ""));
    const engine = perf.engine || tts.provider || "–";
    const voice = perf.pocketVoice || perf.voice || tts.model || "–";
    text($("kvTts"), engine + " · " + voice + (tts.mock ? " · Mock" : ""));
    text($("kvStt"), (stt.provider || "–") + " · " + (stt.model || "–") + (stt.mock ? " · Mock" : ""));
    const profile = perf.voiceProfile || perf.profile || persisted.voice_profile || settings.voice_profile || "–";
    const perfProfile = perf.performanceProfile || perf.performance_profile || settings.performance_profile || persisted.performance_profile || "";
    text($("kvProfile"), perfProfile ? profile + " / " + perfProfile : profile);
    const mode = st.mode || "normal";
    text($("kvMode"), mode + (st.muted ? " · Mikrofon stumm" : "") + (st.hands_free ? " · Hands-free" : "") + (st.wake_word ? " · Wake-Word" : ""));
    const allMock = stt.mock && tts.mock && brain.mock;
    const anyMock = stt.mock || tts.mock || brain.mock || st.mock;
    const tag = $("sourceTag");
    if (tag) {
      tag.textContent = allMock ? "Mock" : (anyMock ? "Teil-Mock" : "Live");
      tag.className = "tag " + (allMock ? "warn" : (anyMock ? "warn" : "ok"));
    }
  }

  function renderMuteButton(st) {
    const muted = !!(st && st.muted);
    const btn = $("muteBtn");
    if (!btn) return;
    btn.classList.toggle("is-on", muted);
    btn.textContent = muted ? "Mikrofon aktivieren" : "Mikrofon stumm";
    btn.setAttribute("aria-pressed", muted ? "true" : "false");
    const fill = $("micMeterFill");
    if (fill) fill.classList.toggle("muted", muted);
  }

  function applyStatus(st, meta) {
    if (!st || typeof st !== "object") return;
    S.status = st;
    S.engineDown = false;
    S.pollFails = 0;
    if (meta && meta.snapshot) {
      setConnection(true, "Live verbunden");
    }
    if (st.turn_id && ["thinking", "speaking", "listening"].includes(String(st.state)) && S.turn.id !== st.turn_id) {
      beginTurn(st.turn_id);
    }
    if (st.last_metrics) renderMetrics(st.last_metrics);
    if (Array.isArray(st.recent_metrics) && st.recent_metrics.length) {
      S.localRecent = st.recent_metrics.slice(-16);
    }
    renderMuteButton(st);
    renderComponents(st);
    renderVoiceInfo(st);
    renderVoiceControls(st, false);
    renderEchoStatus(st);
    renderBadges();
    renderRecentTurns();
    if (st.audio) applyAudio(st.audio);
    if (S.devices) renderDevices(); else renderDevicesActive();
    const offline = st.mode === "offline";
    const muted = !!st.muted;
    const ptt = $("pttBtn");
    if (ptt) {
      ptt.disabled = offline || muted || S.engineDown;
      ptt.title = muted ? "Mikrofon ist stummgeschaltet" : (offline ? "Offline-Modus" : "Push-to-Talk: gedrückt halten und sprechen");
    }
    const askBtn = $("askBtn");
    if (askBtn) askBtn.disabled = offline || S.engineDown;
    renderState();
  }

  function fmtDb(v) {
    if (v == null || !Number.isFinite(Number(v))) return "–";
    const n = Number(v);
    if (n <= -99) return "−∞ dBFS";
    return n.toFixed(1).replace(".", ",") + " dBFS";
  }

  function renderEchoStatus(st) {
    const e = st && st.echo ? st.echo : null;
    if (!e) return;
    const enabled = e.enabled !== false && e.mode !== "off";
    const stateKey = !enabled ? "off" : (e.half_duplex_engaged ? "half_duplex" : (e.state || "idle"));
    const stateLabels = {
      idle: "bereit",
      cancelling: "Echo unterdrückt",
      double_talk: "Doppelsprechen",
      half_duplex: "Halbduplex aktiv",
      off: "aus",
    };
    const tag = $("echoStateTag");
    if (tag) {
      tag.textContent = stateLabels[stateKey] || stateKey;
      const cls = stateKey === "double_talk" ? "warn" : (stateKey === "half_duplex" ? "warn" : (enabled ? "ok" : ""));
      tag.className = "tag" + (cls ? " " + cls : "");
    }
    const eng = e.engine === "webrtc-aec3-pure-rust" ? "WebRTC AEC3 (pure Rust)" : (e.engine === "bypass" || !enabled ? "Bypass (Legacy-Pegelschutz)" : (e.engine || "–"));
    text($("echoEngine"), eng + (e.enabled ? " · aktiv" : ""));
    text($("echoMode"), (e.mode || "–") + " · Referenz " + (e.reference_active ? "aktiv" : "inaktiv"));
    const measured = e.measured_suppression_db != null && Number.isFinite(Number(e.measured_suppression_db)) ? Number(e.measured_suppression_db).toFixed(1).replace(".", ",") + " dB (gemessen)" : "–";
    const erle = e.erle_db != null && Number.isFinite(Number(e.erle_db)) ? Number(e.erle_db).toFixed(1).replace(".", ",") + " dB (AEC3-ERLE)" : "";
    text($("echoSuppression"), measured + (erle ? " · " + erle : ""));
    text($("echoLevels"), "Mic " + fmtDb(e.mic_dbfs) + " · Ref " + fmtDb(e.reference_dbfs) + " · Rest " + fmtDb(e.residual_dbfs));
    text($("echoDelay"), (e.delay_ms != null ? e.delay_ms + " ms" : "–") + " · DSP " + (e.processing_us_avg != null ? Number(e.processing_us_avg).toFixed(0) + " µs/Frame" : "–"));
    const decision = e.last_decision || "–";
    text($("echoBarge"), "akzeptiert " + (e.accepted_barge_ins != null ? e.accepted_barge_ins : "–") + " · verworfen " + (e.rejected_barge_ins != null ? e.rejected_barge_ins : "–") + " · zuletzt " + decision);
    const btn = $("echoHalfDuplexBtn");
    if (btn) {
      const hd = !!e.half_duplex;
      btn.classList.toggle("is-on", hd);
      btn.setAttribute("aria-pressed", hd ? "true" : "false");
      btn.textContent = "Halbduplex-Fallback: " + (hd ? "An" : "Aus");
      btn.disabled = !!S.echoBusy || S.engineDown;
      btn.title = "Optionaler Fallback: blockiert Barge-in während TTS, Stopp/PTT bleibt verfügbar";
    }
    const note = $("echoNote");
    if (note) {
      if (!enabled) note.textContent = "Echo-Schutz aus: Legacy-Pegelschutz aktiv. Barge-in kann bei eigenem Echo erneut auslösen.";
      else if (e.half_duplex) note.textContent = "Halbduplex aktiv: Barge-in während der Sprachausgabe blockiert; Stopp/PTT unterbricht sofort.";
      else note.textContent = "AEC3 mit Wiedergabe-Referenz und Restpegel-Marge; Stopp/PTT bleibt immer möglich.";
    }
  }

  async function toggleEchoHalfDuplex() {
    if (S.echoBusy || !S.status) return;
    const current = !!(S.status.echo && S.status.echo.half_duplex);
    const target = !current;
    S.echoBusy = true;
    const btn = $("echoHalfDuplexBtn");
    if (btn) btn.disabled = true;
    try {
      const res = await api("/v1/voice/settings", { method: "POST", body: { echo_half_duplex: target } });
      if (res && res.status) applyStatus(res.status, {});
      else await pollStatus();
    } catch (err) {
      if (err && err.code !== "unauthorized") {
        showBanner("Halbduplex-Umschaltung fehlgeschlagen: " + (err.message || "Fehler"));
      }
    } finally {
      S.echoBusy = false;
      if (S.status) renderEchoStatus(S.status);
    }
  }

  /* ------------------------------------------------------------------ MIC METER */
  function applyAudio(a) {
    if (!a || typeof a !== "object") return;
    const m = S.mic;
    if (a.provider === "tts-output" || a.source === "tts-output") {
      // Wiedergabe ist kein Mikrofonpegel: Meter ehrlich auf null setzen.
      m.db = null;
      m.pct = 0;
      m.peakPct = 0;
      m.holdPct = 0;
      m.source = "tts-output";
      m.live = !!a.live;
      m.mock = !!a.mock;
      m.speech = false;
      m.vad = 0;
      m.bands = new Array(24).fill(0);
      renderMic();
      return;
    }
    const db = Number.isFinite(Number(a.rms_dbfs)) ? Number(a.rms_dbfs) : -70;
    m.db = clamp(db, -70, 0);
    m.pct = ((m.db + 70) / 70) * 100;
    let peakDb = -70;
    if (Number.isFinite(Number(a.peak)) && Number(a.peak) > 0) {
      peakDb = clamp(20 * Math.log10(Math.max(Number(a.peak), 1e-5)), -70, 0);
    }
    const peakPct = ((peakDb + 70) / 70) * 100;
    if (peakPct > m.holdPct) m.holdPct = peakPct;
    m.peakPct = peakPct;
    m.source = a.source || a.provider || null;
    m.live = !!a.live;
    m.mock = !!a.mock;
    m.speech = !!a.speech;
    m.vad = Number(a.vad_probability) || 0;
    if (Array.isArray(a.bands)) m.bands = a.bands;
    renderMic();
  }

  function sourceLabel(src) {
    switch (String(src || "")) {
      case "microphone": return "Mikrofon";
      case "wav-file": return "WAV-Datei (Test)";
      case "synthetic": return "Testsignal (synthetisch)";
      case "tts-output": return "TTS-Ausgabe";
      case "none": return "kein Signal";
      default: return src || "–";
    }
  }

  function renderMic() {
    const m = S.mic;
    const fill = $("micMeterFill");
    if (fill) fill.style.width = clamp(m.pct, 0, 100).toFixed(1) + "%";
    const marker = $("micPeakMarker");
    if (marker) marker.style.left = clamp(m.holdPct, 0, 100).toFixed(1) + "%";
    const meter = $("micMeter");
    if (meter && m.db != null) meter.setAttribute("aria-valuenow", m.db.toFixed(1));
    text($("micDbfs"), m.db == null ? "– dBFS" : m.db.toFixed(1).replace(".", ",") + " dBFS");
    text($("micPeakText"), "Peak: " + (m.peakPct ? ((m.peakPct / 100) * 70 - 70).toFixed(1).replace(".", ",") + " dBFS" : "–"));
    text($("micVad"), "VAD: " + (m.vad ? Math.round(m.vad * 100) + " %" : "–"));
    const srcEl = $("micSource");
    if (srcEl) {
      if (!m.source) srcEl.textContent = "Quelle: –";
      else if (m.source === "tts-output") srcEl.textContent = "Quelle: TTS-Ausgabe (kein Mikrofonpegel)";
      else srcEl.textContent = "Quelle: " + sourceLabel(m.source) + " · " + (m.live ? "live" : "nicht live") + (m.mock ? " · Mock" : "");
    }
    const sf = $("speechFlag");
    if (sf) {
      sf.dataset.speech = m.speech ? "true" : "false";
      text(sf, m.speech ? "Sprache erkannt" : "keine Sprache");
    }
    const bandsEl = $("micBands");
    if (bandsEl) {
      if (bandsEl.children.length !== 24) {
        bandsEl.textContent = "";
        for (let i = 0; i < 24; i++) bandsEl.appendChild(document.createElement("i"));
      }
      for (let i = 0; i < 24; i++) {
        const v = Math.max(0, Number(m.bands[i]) || 0);
        const dbv = 20 * Math.log10(Math.max(v, 1e-6));
        const h = clamp(((dbv + 60) / 60) * 100, 3, 100);
        bandsEl.children[i].style.height = h.toFixed(1) + "%";
      }
    }
  }

  function decayPeak() {
    const m = S.mic;
    if (m.holdPct > m.pct) m.holdPct = Math.max(m.pct, m.holdPct - 0.35);
    else m.holdPct = m.pct;
    const marker = $("micPeakMarker");
    if (marker) marker.style.left = clamp(m.holdPct, 0, 100).toFixed(1) + "%";
    S.peakTimer = requestAnimationFrame(decayPeak);
  }

  /* ------------------------------------------------------------------ DEVICES */
  function configuredDevices() {
    const st = S.status || {};
    const settings = st.settings || {};
    const persisted = settings.persisted || {};
    return {
      input: persisted.input_device !== undefined && persisted.input_device !== null ? persisted.input_device : (settings.input_device || ""),
      output: persisted.output_device !== undefined && persisted.output_device !== null ? persisted.output_device : (settings.output_device || ""),
    };
  }

  async function refreshDevices(silent) {
    if (S.authBlocked || !S.token) return;
    try {
      const d = await api("/v1/voice/devices");
      S.devices = d;
      renderDevices();
    } catch (err) {
      if (!silent && err && err.code !== "unauthorized") setDeviceMsg("Geräteabfrage fehlgeschlagen: " + err.message, "bad");
    }
  }

  function fillSelect(sel, items, configured, activeName, autoLabel) {
    if (!sel) return;
    if (document.activeElement === sel && sel.dataset.loaded === "true") {
      // Auswahl nicht unter dem Nutzer neu aufbauen.
      return;
    }
    const prev = sel.value;
    sel.textContent = "";
    const auto = document.createElement("option");
    auto.value = "";
    auto.textContent = autoLabel + (activeName ? " (aktiv: " + activeName + ")" : "");
    sel.appendChild(auto);
    let foundConfigured = !configured;
    for (const name of items) {
      const opt = document.createElement("option");
      opt.value = name;
      opt.textContent = name;
      if (name === configured) foundConfigured = true;
      sel.appendChild(opt);
    }
    if (configured && !foundConfigured) {
      const opt = document.createElement("option");
      opt.value = configured;
      opt.textContent = configured + " (nicht gefunden)";
      sel.appendChild(opt);
    }
    let target = configured || "";
    if (prev && (prev === "" || items.includes(prev) || prev === configured)) target = prev;
    sel.value = target;
    sel.dataset.loaded = "true";
  }

  function renderDevices() {
    const d = S.devices;
    const st = S.status || {};
    const cfg = configuredDevices();
    if (d) {
      const inputs = Array.isArray(d.inputs) ? d.inputs : [];
      const outputs = Array.isArray(d.outputs) ? d.outputs : [];
      const activeIn = (d.activeInput && d.activeInput.device) || (st.input && st.input.device) || "";
      const activeOut = (d.activeOutput && d.activeOutput.device) || (st.output && st.output.device) || "";
      fillSelect($("inputSelect"), inputs, cfg.input, activeIn, "Automatisch (bevorzugt INZONE H3)");
      fillSelect($("outputSelect"), outputs, cfg.output, activeOut, "Automatisch (bevorzugt INZONE H3)");
    }
    renderDevicesActive();
  }

  function renderDevicesActive() {
    const st = S.status || {};
    const d = S.devices || {};
    const inp = st.input || d.activeInput || {};
    const out = st.output || d.activeOutput || {};
    const inName = inp.device || "–";
    const outName = out.device || "–";
    text($("activeInputText"), "Aktiv: " + inName + (inp.backend ? " (" + inp.backend + (inp.live === false ? ", nicht verfügbar" : "") + ")" : ""));
    text($("activeOutputText"), "Aktiv: " + outName + (out.backend ? " (" + out.backend + (out.live === false ? ", nicht verfügbar" : "") + ")" : ""));
  }

  function setDeviceMsg(msg, cls) {
    const el = $("deviceMsg");
    if (!el) return;
    el.textContent = msg;
    el.className = "device-msg mono" + (cls ? " " + cls : "");
  }

  async function switchDevice(field, value, selectEl) {
    if (S.deviceBusy) return;
    const label = field === "input_device" ? "Mikrofon" : "Ausgabe";
    const before = configuredDevices()[field === "input_device" ? "input" : "output"] || "";
    S.deviceBusy = true;
    if (selectEl) selectEl.disabled = true;
    setDeviceMsg(label + " wird umgestellt …", "");
    try {
      const body = {};
      body[field] = value;
      const res = await api("/v1/voice/settings", { method: "POST", body });
      const switched = res && res.deviceSwitch ? res.deviceSwitch : null;
      if (switched && switched.ok === false) {
        throw new ApiError("device_switch_failed", switched.detail || switched.message || "Gerätewechsel fehlgeschlagen", true);
      }
      setDeviceMsg(label + " umgestellt auf: " + (value || "Automatisch") + " – ohne Neustart.", "ok");
      await pollStatus();
      await refreshDevices(true);
      if (S.devices) renderDevices();
    } catch (err) {
      if (err && err.code === "unauthorized") return;
      setDeviceMsg(label + " konnte nicht umgestellt werden: " + (err && err.message ? err.message : "Fehler"), "bad");
      showBanner(label + " konnte nicht umgestellt werden: " + (err && err.message ? err.message : "Fehler"));
      if (selectEl) selectEl.value = before;
    } finally {
      S.deviceBusy = false;
      if (selectEl) selectEl.disabled = false;
      if (S.status) renderVoiceInfo(S.status);
    }
  }

  /* ------------------------------------------------------------------ TURN + EVENTS */
  function beginTurn(turnId) {
    S.turn = {
      id: turnId || null,
      sttPhase: null,
      brainPhase: null,
      hasFirstDelta: false,
      deterministic: false,
      ttsStarted: false,
      answer: "",
      transcript: "",
    };
    S.answerSegments = 0;
    text($("turnTag"), turnId ? "Turn " + shortTurn(turnId) : "Turn —");
    setTranscriptText("", true, "–");
    setAnswerText("", true, "–");
  }

  function setTranscriptText(value, empty, meta) {
    const el = $("transcriptText");
    if (!el) return;
    const v = value == null ? "" : String(value);
    el.dataset.empty = empty ? "true" : "false";
    el.textContent = empty ? "Noch kein Transkript in dieser Sitzung." : v;
    if (meta !== undefined) text($("transcriptMeta"), meta);
  }

  function setAnswerText(value, empty, meta) {
    const el = $("answerText");
    if (!el) return;
    const v = value == null ? "" : String(value);
    el.dataset.empty = empty ? "true" : "false";
    el.textContent = empty ? "Noch keine Antwort in dieser Sitzung." : v;
    if (meta !== undefined) text($("answerMeta"), meta);
  }

  function appendAnswer(segment, meta) {
    const seg = String(segment || "").trim();
    if (!seg) return;
    if (S.turn.answer && S.turn.answer.includes(seg)) {
      if (meta !== undefined) text($("answerMeta"), meta);
      return;
    }
    S.turn.answer = S.turn.answer ? S.turn.answer.replace(/\s+$/, "") + " " + seg : seg;
    S.answerSegments += 1;
    setAnswerText(S.turn.answer, false, meta);
  }

  function handleEvent(ev) {
    const kind = ev.type;
    const d = ev.data && typeof ev.data === "object" ? ev.data : {};
    const now = Date.now();

    switch (kind) {
      case "voice.state": {
        if (S.status) {
          S.status.state = d.state || S.status.state;
          if (d.detail !== undefined) S.status.detail = d.detail;
          if (d.mode !== undefined) S.status.mode = d.mode;
          if (d.muted !== undefined) S.status.muted = !!d.muted;
          if (d.capturing !== undefined) S.status.capturing = !!d.capturing;
          if (d.turnId !== undefined) S.status.turn_id = d.turnId;
          if (d.state !== "interrupted") {
            // Fehlerhinweis bleibt zeitlich begrenzt und wird nicht künstlich verlängert.
          }
        }
        renderMuteButton(S.status);
        renderBadges();
        renderState();
        break;
      }
      case "voice.turn": {
        const turnId = d.turnId || null;
        if (d.phase === "start" && turnId) {
          if (S.turn.id !== turnId) beginTurn(turnId);
          S.lastError = null;
          S.turn.sttPhase = null;
          S.turn.brainPhase = null;
          S.turn.hasFirstDelta = false;
          S.turn.ttsStarted = false;
          S.turn.rawStream = false;
          S.answerSegments = 0;
          S.lastInterruptAt = 0;
          S.lastBargeAt = 0;
        } else if (d.phase === "preempted" || d.phase === "cancelled") {
          if (d.phase === "cancelled") S.lastInterruptAt = now;
        }
        if (turnId) text($("turnTag"), "Turn " + shortTurn(turnId));
        if (d.phase === "final" && d.outcome && d.outcome !== "completed" && d.outcome !== "clarify") {
          if (d.outcome === "cancelled" || d.outcome === "stopped") S.lastInterruptAt = now;
        }
        break;
      }
      case "voice.stt": {
        const turnId = d.turnId || S.turn.id;
        if (turnId && S.turn.id !== turnId) beginTurn(turnId);
        if (d.phase === "start") {
          S.turn.sttPhase = "start";
          text($("transcriptMeta"), "erkennt …" + (d.provider ? " · " + d.provider : ""));
        } else if (d.phase === "final") {
          S.turn.sttPhase = "final";
          const txt = String(d.text == null ? "" : d.text).trim();
          S.turn.transcript = txt;
          const metaBits = [];
          if (d.provider) metaBits.push(d.provider);
          if (d.model) metaBits.push(d.model);
          if (d.latencyMs != null) metaBits.push("STT " + fmtMs(d.latencyMs));
          if (d.audioMs != null) metaBits.push("Audio " + fmtMs(d.audioMs));
          if (d.mock) metaBits.push("Mock");
          if (d.source) metaBits.push(d.source);
          if (txt) setTranscriptText(txt, false, metaBits.join(" · "));
          else setTranscriptText("(kein Text erkannt)", false, ("leer · " + metaBits.join(" · ")).replace(/^leer · $/, "leer"));
        } else if (d.phase === "error") {
          S.turn.sttPhase = "error";
          if (d.code !== "cancelled") {
            S.lastError = { code: d.code, message: d.message || "Spracherkennung fehlgeschlagen", context: "Spracherkennung" };
            S.lastErrorAt = now;
          }
        }
        break;
      }
      case "voice.brain": {
        const turnId = d.turnId || S.turn.id;
        if (turnId && S.turn.id !== turnId) beginTurn(turnId);
        if (d.phase === "start") {
          S.turn.brainPhase = "start";
          text($("answerMeta"), "wartet auf Antwort" + (d.provider ? " · " + d.provider : "") + (d.model ? " / " + d.model : ""));
        } else if (d.phase === "first_delta") {
          S.turn.hasFirstDelta = true;
          if (S.turn.brainPhase === "start") S.turn.brainPhase = "streaming";
        } else if (d.phase === "deterministic") {
          S.turn.brainPhase = "deterministic";
          S.turn.hasFirstDelta = true;
          S.turn.deterministic = true;
          if (d.text) {
            S.turn.answer = String(d.text);
            const bits = ["deterministisch", d.provider || ""].filter(Boolean);
            setAnswerText(S.turn.answer, false, bits.join(" · "));
          }
        } else if (d.phase === "done") {
          S.turn.brainPhase = "done";
          const bits = [];
          if (d.provider) bits.push(d.provider);
          if (d.latencyMs != null) bits.push("Brain " + fmtMs(d.latencyMs));
          if (S.answerSegments) bits.push(S.answerSegments + " Segmente");
          if (S.turn.answer) setAnswerText(S.turn.answer, false, bits.join(" · "));
          else if (S.answerSegments === 0) text($("answerMeta"), bits.join(" · ") || "–");
        } else if (d.phase === "skipped") {
          S.turn.brainPhase = "skipped";
        } else if (d.phase === "error") {
          S.turn.brainPhase = "error";
          if (d.code !== "cancelled") {
            S.lastError = { code: d.code, message: d.message || "Antwortmodell fehlgeschlagen", context: "Antwortmodell" };
            S.lastErrorAt = now;
          }
        }
        break;
      }
      case "voice.answer_delta": {
        const turnId = d.turnId || S.turn.id;
        if (turnId && S.turn.id !== turnId) beginTurn(turnId);
        const raw = d.text != null ? String(d.text) : (S.turn.answer || "") + String(d.delta || "");
        S.turn.rawStream = true;
        S.turn.answer = raw;
        S.turn.hasFirstDelta = true;
        if (S.turn.brainPhase === "start" || S.turn.brainPhase === "first_delta") S.turn.brainPhase = "streaming";
        const bits = ["Antwort streamt"];
        if (d.chars != null) bits.push(d.chars + " Zeichen");
        setAnswerText(raw, false, bits.join(" · "));
        break;
      }
      case "voice.tts": {
        const turnId = d.turnId || S.turn.id;
        if (turnId && S.turn.id !== turnId) beginTurn(turnId);
        if (d.phase === "segment") {
          S.turn.ttsStarted = true;
          const bits = [];
          if (d.provider) bits.push(d.provider);
          const voiceName = d.voice || d.model;
          if (voiceName) bits.push(String(voiceName));
          if (d.streaming) bits.push("Streaming");
          if (d.synthMs != null) bits.push(fmtMs(d.synthMs));
          if (d.text && S.turn.rawStream) {
            // Raw streamed answer already shown; only update the metadata line.
            const el = $("answerMeta");
            if (el && S.turn.answer) el.textContent = S.turn.answer.length + " Zeichen · " + bits.join(" · ");
          } else if (d.text) {
            appendAnswer(d.text, bits.join(" · "));
          }
        } else if (d.phase === "error") {
          if (d.code !== "cancelled") {
            S.lastError = { code: d.code, message: d.message || "Sprachausgabe fehlgeschlagen", context: "Sprachausgabe" };
            S.lastErrorAt = now;
          }
        }
        break;
      }
      case "voice.tts.stream": {
        if (d.phase === "end" && d.chunks != null) {
          const el = $("answerMeta");
          if (el && S.turn.answer) {
            const base = el.textContent && el.textContent !== "–" ? el.textContent + " · " : "";
            el.textContent = base + d.chunks + " Audiochunks";
          }
        }
        break;
      }
      case "voice.interrupt": {
        S.lastInterruptAt = now;
        S.lastError = null;
        if (S.status) { S.status.state = "interrupted"; S.status.detail = "Unterbrochen"; }
        renderState();
        break;
      }
      case "voice.barge_in": {
        S.lastBargeAt = now;
        if (d.phase === "preempted") S.lastInterruptAt = now;
        break;
      }
      case "voice.error": {
        if (d.code === "cancelled") break;
        S.lastError = { code: d.code, message: d.message || "Fehler", context: d.context || "" };
        S.lastErrorAt = now;
        renderState();
        break;
      }
      case "voice.worker": {
        const comp = d.component || d.name || "Worker";
        const status = String(d.status || d.state || d.phase || "").toLowerCase();
        const detail = d.detail || d.message || "";
        const okStates = ["spawned", "ready", "restarted", "recovered", "started", "ok", "running"];
        const badStates = ["exited", "dead", "restarting", "restart", "recovering", "failed", "error"];
        const bad = badStates.includes(status) ||
          (d.exitCode !== undefined && d.exitCode !== null && !okStates.includes(status));
        if (d.recovered === true || okStates.includes(status)) {
          S.recoveryActive = false;
          S.recoveryAt = now;
          S.recoveryRecovered = true;
          S.recoveryDetail = comp + " wieder bereit" + (d.restarts != null ? " (Neustarts: " + d.restarts + ")" : "") + (detail ? " · " + detail : "");
          S.lastError = null;
        } else if (bad) {
          S.recoveryActive = true;
          S.recoveryAt = now;
          S.recoveryRecovered = false;
          S.recoveryDetail = comp + (status ? ": " + status : "") + (d.exitCode !== undefined && d.exitCode !== null ? " (Exitcode " + d.exitCode + ")" : "") + (detail ? " · " + detail : "");
        }
        renderState();
        break;
      }
      case "voice.recovery": {
        const comp = d.component || d.name || "Komponente";
        if (d.recovered === true || d.status === "recovered" || d.status === "ok") {
          S.recoveryActive = false;
          S.recoveryAt = now;
          S.recoveryRecovered = true;
          S.recoveryDetail = comp + " wiederhergestellt" + (d.restarts != null ? " (Neustarts: " + d.restarts + ")" : "") + (d.detail ? " · " + d.detail : "");
        } else {
          S.recoveryActive = true;
          S.recoveryAt = now;
          S.recoveryRecovered = false;
          S.recoveryDetail = comp + ": " + (d.detail || d.status || "Wiederherstellung läuft") + (d.attempt != null ? " (Versuch " + d.attempt + ")" : "");
        }
        renderState();
        break;
      }
      case "voice.devices": {
        refreshDevices(true);
        renderState();
        break;
      }
      case "voice.muted": {
        if (S.status && d.muted !== undefined) S.status.muted = !!d.muted;
        renderMuteButton(S.status);
        break;
      }
      case "voice.mode": {
        if (S.status && d.mode) S.status.mode = d.mode;
        break;
      }
      case "voice.metrics": {
        const m = Object.assign({}, d);
        const last = S.localRecent[S.localRecent.length - 1];
        const dup = last && last.turn_id === m.turn_id && last.outcome === m.outcome && last.total_ms === m.total_ms;
        if (!dup) {
          S.localRecent.push(m);
          if (S.localRecent.length > 16) S.localRecent.shift();
        }
        renderMetrics(m);
        renderRecentTurns();
        break;
      }
      case "voice.audio": {
        applyAudio(d);
        break;
      }
      case "voice.settings": {
        if (S.status && d.settings) {
          S.status.settings = d.settings;
          S.voiceUi.lastSig = "";
          renderVoiceControls(S.status, !!d.reset);
        }
        refreshDevices(true);
        break;
      }
      case "voice.echo": {
        if (S.status) {
          if (!S.status.echo || typeof S.status.echo !== "object") S.status.echo = {};
          const e = S.status.echo;
          if (d.phase === "settings") {
            if (d.mode !== undefined) e.mode = d.mode;
            if (d.enabled !== undefined) e.enabled = !!d.enabled;
            if (d.halfDuplex !== undefined) e.half_duplex = !!d.halfDuplex;
            if (d.residualMarginDb !== undefined) e.residual_margin_db = d.residualMarginDb;
            if (d.state !== undefined) e.state = d.state;
          } else if (d.phase === "barge_in_suppressed") {
            if (d.rejectedBargeIns !== undefined) e.rejected_barge_ins = d.rejectedBargeIns;
            e.last_decision = d.reason === "half_duplex" ? "half_duplex" : "suppress_echo";
          }
          renderEchoStatus(S.status);
        }
        break;
      }
      default:
        break;
    }

    pushEventLog(ev);
    if (kind !== "voice.audio") {
      renderBadges();
      renderState();
    }
  }

  function summarizeEvent(ev) {
    const d = ev.data && typeof ev.data === "object" ? ev.data : {};
    switch (ev.type) {
      case "voice.state": return String(d.state || "") + (d.detail ? " · " + d.detail : "");
      case "voice.stt": return String(d.phase || "") + (d.text ? " · " + String(d.text).slice(0, 100) : "") + (d.code ? " · " + d.code : "");
      case "voice.turn": return String(d.phase || "") + (d.outcome ? " · " + d.outcome : "") + (d.reason ? " · " + d.reason : "");
      case "voice.answer_delta": return "Antwort streamt · " + String(d.chars != null ? d.chars + " Zeichen" : "");
      case "voice.brain": return String(d.phase || "") + (d.provider ? " · " + d.provider : "") + (d.code ? " · " + d.code : "");
      case "voice.tts": return String(d.phase || "") + (d.provider ? " · " + d.provider : "") + (d.model ? " / " + d.model : "");
      case "voice.barge_in": return String(d.phase || "") + (d.latencyMs != null ? " · " + fmtMs(d.latencyMs) : "");
      case "voice.interrupt": return String(d.phase || "") + (d.latencyMs != null ? " · " + fmtMs(d.latencyMs) : "");
      case "voice.worker": return String(d.component || d.name || "Worker") + " · " + String(d.status || d.state || "") + (d.exitCode != null ? " · Exit " + d.exitCode : "") + (d.restarts != null ? " · Neustarts " + d.restarts : "");
      case "voice.recovery": return String(d.component || d.name || "Komponente") + " · " + (d.recovered ? "wiederhergestellt" : "läuft") + (d.detail ? " · " + d.detail : "");
      case "voice.devices": return String(d.detail || "Audiogeräte aktualisiert");
      case "voice.metrics": return String(d.outcome || "") + " · " + fmtMs(d.total_ms) + (d.error ? " · " + d.error : "");
      case "voice.echo": return String(d.phase || "Echo") + (d.reason ? " · " + d.reason : "") + (d.measuredSuppressionDb != null ? " · " + Number(d.measuredSuppressionDb).toFixed(1) + " dB" : "") + (d.halfDuplex ? " · Halbduplex" : "");
      case "voice.error": return String(d.code || "Fehler") + " · " + String(d.message || "");
      default: return ev.type || "";
    }
  }

  function pushEventLog(ev) {
    let level = "";
    const d = ev.data && typeof ev.data === "object" ? ev.data : {};
    if (ev.type === "voice.error" || ev.type === "voice.stt" && d.phase === "error" || ev.type === "voice.tts" && d.phase === "error" || ev.type === "voice.brain" && d.phase === "error") {
      level = "bad";
    } else if (ev.type === "voice.worker" || ev.type === "voice.recovery") {
      const st = String(d.status || "").toLowerCase();
      level = ["spawned", "ready", "restarted", "recovered", "started", "ok"].includes(st) || d.recovered === true ? "ok" : "warn";
    } else if (ev.type === "voice.turn" && d.phase === "final") {
      level = d.outcome === "completed" || d.outcome === "clarify" ? "ok" : (["cancelled", "stopped"].includes(d.outcome) ? "warn" : "bad");
    } else if (ev.type === "voice.metrics") {
      level = d.outcome === "completed" || d.outcome === "clarify" ? "ok" : (d.outcome === "cancelled" ? "warn" : (d.outcome ? "bad" : ""));
    } else if (ev.type === "voice.barge_in" || ev.type === "voice.interrupt") {
      level = "warn";
    } else if (ev.type === "voice.echo" && d.phase === "barge_in_suppressed") {
      level = "warn";
    } else if (ev.type === "voice.state") {
      level = ["idle", "follow_up"].includes(d.state) ? "ok" : "";
    }
    S.events.unshift({ ts: ev.ts_ms || Date.now(), type: ev.type, summary: summarizeEvent(ev), level });
    if (S.events.length > 80) S.events.length = 80;
    renderEventLog();
  }

  function renderEventLog() {
    const el = $("eventLog");
    if (!el) return;
    el.textContent = "";
    if (!S.events.length) {
      const p = document.createElement("div");
      p.className = "ev";
      p.textContent = "Noch keine Ereignisse.";
      el.appendChild(p);
      return;
    }
    for (const e of S.events) {
      const row = document.createElement("div");
      row.className = "ev" + (e.level ? " " + e.level : "");
      const time = document.createElement("time");
      time.textContent = nowLabel(e.ts);
      const body = document.createElement("span");
      const b = document.createElement("b");
      b.textContent = String(e.type).replace(/^voice\./, "") + " ";
      body.appendChild(b);
      body.appendChild(document.createTextNode(e.summary));
      row.appendChild(time);
      row.appendChild(body);
      el.appendChild(row);
    }
  }

  /* ------------------------------------------------------------------ VOICE CONTROL / PRONUNCIATION */
  function voiceProfiles(st) {
    const list = st && st.performance && Array.isArray(st.performance.profiles)
      ? st.performance.profiles.filter((p) => p && p.id)
      : [];
    return list;
  }

  function engineForVoiceProfile(profileId, st) {
    const found = voiceProfiles(st).find((p) => p.id === profileId);
    if (found && found.engine) return String(found.engine);
    if (profileId === "kokoro_victoria") return "kokoro";
    if (String(profileId).startsWith("pocket_")) return "pocket";
    if (profileId === "thorsten" || profileId === "kerstin" || profileId === "thorsten_fun") return "piper";
    if (profileId === "jonas" || profileId === "lena") return "canora";
    if (String(profileId).startsWith("qwen_")) return "qwen3";
    return "general";
  }

  function fmtSpeed(v) {
    const n = Number(v);
    return (Number.isFinite(n) ? n : 1).toFixed(2).replace(".", ",") + "×";
  }

  function voiceSettings() {
    return (S.status && S.status.settings && typeof S.status.settings === "object") ? S.status.settings : {};
  }

  function updateVoiceSpeedNote() {
    const sel = $("voiceProfileSelect");
    const profile = sel ? sel.value : "";
    const engine = engineForVoiceProfile(profile, S.status);
    const note = $("voiceSpeedNote");
    if (!note) return;
    const base = "Wird pro Stimme in voice-settings.json gespeichert und nur fuer die Sprachausgabe angewendet.";
    if (engine === "pocket") {
      note.textContent = "Pocket TTS 6L hat keinen Tempo-Parameter: Wert wird gespeichert, wirkt aber erst bei Kokoro/Piper/Canora/Qwen3. " + base;
    } else if (engine === "general") {
      note.textContent = "Effektive Stimme wird beim Sprechen aufgeloest (Auto-Fallback). " + base;
    } else {
      note.textContent = "Sprechtempo fuer " + engine + ". " + base;
    }
  }

  function renderDictTable() {
    const tbody = $("dictTable");
    if (!tbody) return;
    const entries = S.voiceUi.custom || [];
    text($("dictCount"), String(entries.length));
    tbody.textContent = "";
    if (!entries.length) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 5;
      td.className = "muted";
      td.textContent = "Noch keine benutzerdefinierten Eintraege.";
      tr.appendChild(td);
      tbody.appendChild(tr);
      return;
    }
    entries.forEach((e, idx) => {
      const tr = document.createElement("tr");
      const cells = [
        e.term || "–",
        e.text_pocket || "–",
        e.text_kokoro || "–",
        e.ipa_kokoro || "–",
      ];
      for (const c of cells) {
        const td = document.createElement("td");
        td.textContent = c;
        tr.appendChild(td);
      }
      const tdAct = document.createElement("td");
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "ghost-btn small remove-entry";
      btn.dataset.dictIndex = String(idx);
      btn.textContent = "Entfernen";
      tdAct.appendChild(btn);
      tr.appendChild(tdAct);
      tbody.appendChild(tr);
    });
  }

  function renderVoiceControls(st, force) {
    const panel = $("voiceControlPanel");
    if (!panel || !st) return;
    const settings = voiceSettings();
    const ui = S.voiceUi;
    const profiles = voiceProfiles(st);
    const sel = $("voiceProfileSelect");
    const profileSig = profiles.map((p) => p.id + "|" + p.label + "|" + (p.available ? "1" : "0")).join(";");
    if (sel && ui.profileSig !== profileSig) {
      ui.profileSig = profileSig;
      sel.textContent = "";
      const autoOpt = document.createElement("option");
      autoOpt.value = "auto";
      autoOpt.textContent = "Auto (verfuegbarer Standard)";
      sel.appendChild(autoOpt);
      for (const p of profiles) {
        const opt = document.createElement("option");
        opt.value = p.id;
        opt.textContent = p.label + (p.available ? "" : " (nicht verfuegbar)");
        sel.appendChild(opt);
      }
    }
    const currentProfile = settings.voice_profile || "auto";
    const panelFocused = panel.contains(document.activeElement);
    if (panelFocused && !force && ui.loaded) return;
    const sig = JSON.stringify({
      p: currentProfile,
      s: settings.voice_speeds || {},
      g: settings.tts_speed,
      pause: settings.sentence_pause_ms,
      c: settings.pronunciation_entries || [],
    });
    if (!force && ui.loaded && sig === ui.lastSig) {
      updateVoiceSpeedNote();
      return;
    }
    ui.loaded = true;
    ui.lastSig = sig;
    if (sel) {
      if (![...sel.options].some((o) => o.value === currentProfile)) {
        const opt = document.createElement("option");
        opt.value = currentProfile;
        opt.textContent = currentProfile;
        sel.appendChild(opt);
      }
      sel.value = currentProfile;
    }
    const speeds = settings.voice_speeds || {};
    const speed = Number.isFinite(Number(speeds[currentProfile]))
      ? Number(speeds[currentProfile])
      : (Number.isFinite(Number(settings.tts_speed)) ? Number(settings.tts_speed) : 1);
    const speedInput = $("voiceSpeedInput");
    if (speedInput) speedInput.value = String(clamp(speed, 0.5, 2));
    text($("voiceSpeedValue"), fmtSpeed(speed));
    const pause = Number.isFinite(Number(settings.sentence_pause_ms)) ? Number(settings.sentence_pause_ms) : 130;
    const pauseInput = $("sentencePauseInput");
    if (pauseInput) pauseInput.value = String(clamp(pause, 0, 600));
    text($("sentencePauseValue"), Math.round(pause) + " ms");
    const profile = profiles.find((p) => p.id === currentProfile);
    const resolved = st.performance && st.performance.voiceProfile ? st.performance.voiceProfile : null;
    text($("voiceProfileMeta"), "Konfiguriert: " + currentProfile + (resolved ? " · aufgeloest: " + resolved : "") + (profile && !profile.available ? " · Modell nicht verfuegbar" : ""));
    const tag = $("voiceControlTag");
    if (tag) tag.textContent = currentProfile;
    ui.custom = Array.isArray(settings.pronunciation_entries) ? settings.pronunciation_entries.map((e) => Object.assign({}, e)) : [];
    renderDictTable();
    updateVoiceSpeedNote();
    if (!ui.previewDone) {
      ui.previewDone = true;
      setTimeout(() => { runPronPreview(); }, 50);
    }
  }

  async function loadBuiltinDictionary() {
    if (S.voiceUi.buildingBuiltin) return;
    S.voiceUi.buildingBuiltin = true;
    try {
      const data = await api("/v1/voice/pronunciation", { method: "GET" });
      const rows = Array.isArray(data.builtin) ? data.builtin : [];
      S.voiceUi.builtinCount = rows.length;
      text($("dictBuiltinCount"), String(rows.length));
      const tbody = $("dictBuiltinTable");
      if (!tbody) return;
      tbody.textContent = "";
      for (const e of rows) {
        const tr = document.createElement("tr");
        const values = [
          e.term || "–",
          e.language || "–",
          e.text_pocket || "–",
          e.text_kokoro || "–",
          e.ipa_kokoro || (e.ipa_kokoro_en ? e.ipa_kokoro_en + " (en)" : "–"),
        ];
        for (const v of values) {
          const td = document.createElement("td");
          td.textContent = v;
          tr.appendChild(td);
        }
        tbody.appendChild(tr);
      }
    } catch (err) {
      if (err && err.code !== "unauthorized") text($("dictBuiltinTable"), "Eingebaute Regeln konnten nicht geladen werden: " + err.message);
    } finally {
      S.voiceUi.buildingBuiltin = false;
    }
  }

  async function saveVoiceSettings() {
    const sel = $("voiceProfileSelect");
    const speedInput = $("voiceSpeedInput");
    const pauseInput = $("sentencePauseInput");
    if (!sel) return;
    const profile = sel.value || "auto";
    const speed = clamp(parseFloat(speedInput ? speedInput.value : "1") || 1, 0.5, 2);
    const pause = Math.round(clamp(parseInt(pauseInput ? pauseInput.value : "130", 10) || 0, 0, 600));
    const speeds = Object.assign({}, voiceSettings().voice_speeds || {});
    if (profile !== "auto") speeds[profile] = speed;
    const btn = $("saveVoiceBtn");
    if (btn) btn.disabled = true;
    text($("voiceSaveMsg"), "Speichere …");
    try {
      const res = await api("/v1/voice/settings", {
        method: "POST",
        body: {
          voice_profile: profile,
          voice_speeds: speeds,
          sentence_pause_ms: pause,
          pronunciation_entries: S.voiceUi.custom || [],
        },
      });
      if (res && res.status) applyStatus(res.status, {});
      else if (res && res.settings && S.status) S.status.settings = res.settings;
      S.voiceUi.lastSig = "";
      renderVoiceControls(S.status, true);
      text($("voiceSaveMsg"), "Gespeichert (nur Sprachausgabe; Bildschirmtext unveraendert).");
      runPronPreview();
    } catch (err) {
      text($("voiceSaveMsg"), "Fehler: " + (err && err.message ? err.message : "Speichern fehlgeschlagen"));
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  async function resetVoiceSettings() {
    if (!window.confirm("Stimme, Sprechtempo, Satzpause und benutzerdefiniertes Aussprachewoerterbuch auf Standard zuruecksetzen?")) return;
    const btn = $("resetVoiceBtn");
    if (btn) btn.disabled = true;
    text($("voiceSaveMsg"), "Setze zurueck …");
    try {
      const res = await api("/v1/voice/settings/reset", { method: "POST", body: {} });
      if (res && res.status) applyStatus(res.status, {});
      S.voiceUi.lastSig = "";
      S.voiceUi.custom = [];
      renderVoiceControls(S.status, true);
      text($("voiceSaveMsg"), "Standardwerte wiederhergestellt.");
      runPronPreview();
    } catch (err) {
      text($("voiceSaveMsg"), "Fehler: " + (err && err.message ? err.message : "Zuruecksetzen fehlgeschlagen"));
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  async function runPronPreview() {
    const input = $("pronPreviewInput");
    if (!input || !input.value.trim()) return;
    const sel = $("voiceProfileSelect");
    const btn = $("pronPreviewBtn");
    if (btn) btn.disabled = true;
    text($("pronPreviewMeta"), "Berechne …");
    try {
      const res = await api("/v1/voice/pronunciation/preview", {
        method: "POST",
        body: {
          text: input.value,
          voice_profile: sel && sel.value ? sel.value : undefined,
        },
      });
      const p = res && res.plan ? res.plan : {};
      text($("pronOriginal"), p.original || "–");
      text($("pronNormalized"), p.normalized || "–");
      text($("pronEngineText"), p.engine_text || "–");
      text($("pronIpa"), p.ipa || "– (Textpfad / keine direkten IPA-Segmente)");
      const bits = [
        String(res.engine || p.engine || "?").toUpperCase(),
        String(res.voiceProfile || ""),
        "Sprache " + (p.context_language || "?"),
        fmtSpeed(res.speed),
        "Pause " + (res.sentencePauseMs != null ? res.sentencePauseMs : "?") + " ms",
      ];
      if (p.markers_removed) bits.push(p.markers_removed + " Marker entfernt");
      if (p.applied && p.applied.length) bits.push(p.applied.length + " Varianten");
      text($("pronPreviewMeta"), bits.filter(Boolean).join(" · "));
      const warn = $("pronPreviewWarn");
      if (warn) {
        const notes = [];
        if (res.speedNote) notes.push(res.speedNote);
        if (Array.isArray(p.warnings)) notes.push(...p.warnings);
        warn.hidden = notes.length === 0;
        text(warn, notes.join(" · "));
      }
    } catch (err) {
      text($("pronPreviewMeta"), "Fehler");
      const warn = $("pronPreviewWarn");
      if (warn) {
        warn.hidden = false;
        text(warn, err && err.message ? err.message : "Vorschau fehlgeschlagen");
      }
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  async function persistCustomEntries(message) {
    const res = await api("/v1/voice/settings", {
      method: "POST",
      body: { pronunciation_entries: S.voiceUi.custom || [] },
    });
    if (res && res.status) applyStatus(res.status, {});
    else if (res && res.settings && S.status) S.status.settings = res.settings;
    S.voiceUi.lastSig = "";
    renderVoiceControls(S.status, true);
    text($("voiceSaveMsg"), message || "Woerterbuch gespeichert.");
    runPronPreview();
  }

  async function addDictEntry(ev) {
    ev.preventDefault();
    const term = ($("dictTerm") && $("dictTerm").value || "").trim();
    if (!term) {
      text($("voiceSaveMsg"), "Bitte einen Begriff eingeben.");
      return;
    }
    const entry = { term, enabled: true };
    const pocket = ($("dictPocket") && $("dictPocket").value || "").trim();
    const kokoroText = ($("dictKokoroText") && $("dictKokoroText").value || "").trim();
    const ipa = ($("dictKokoroIpa") && $("dictKokoroIpa").value || "").trim();
    if (pocket) entry.text_pocket = pocket;
    if (kokoroText) entry.text_kokoro = kokoroText;
    if (ipa) entry.ipa_kokoro = ipa;
    if (!pocket && !kokoroText && !ipa) {
      text($("voiceSaveMsg"), "Mindestens eine Variante (Pocket-Text, Kokoro-Text oder Kokoro-IPA) angeben.");
      return;
    }
    const list = S.voiceUi.custom || [];
    const previous = list.map((e) => Object.assign({}, e));
    const idx = list.findIndex((e) => String(e.term || "").toLowerCase() === term.toLowerCase());
    if (idx >= 0) list[idx] = entry;
    else list.push(entry);
    S.voiceUi.custom = list;
    renderDictTable();
    try {
      await persistCustomEntries("Eintrag gespeichert: " + term);
      for (const id of ["dictTerm", "dictPocket", "dictKokoroText", "dictKokoroIpa"]) { if ($(id)) $(id).value = ""; }
    } catch (err) {
      // Roll back local state when the server rejects an entry (e.g. bad IPA).
      S.voiceUi.custom = previous;
      renderDictTable();
      text($("voiceSaveMsg"), "Fehler: " + (err && err.message ? err.message : "Eintrag ungueltig"));
    }
  }

  async function removeDictEntry(ev) {
    const btn = ev.target && ev.target.closest ? ev.target.closest("button[data-dict-index]") : null;
    if (!btn) return;
    const idx = parseInt(btn.dataset.dictIndex || "-1", 10);
    const list = S.voiceUi.custom || [];
    if (idx < 0 || idx >= list.length) return;
    const previous = list.map((e) => Object.assign({}, e));
    const removed = list[idx].term;
    list.splice(idx, 1);
    S.voiceUi.custom = list;
    renderDictTable();
    try {
      await persistCustomEntries("Eintrag entfernt: " + removed);
    } catch (err) {
      S.voiceUi.custom = previous;
      renderDictTable();
      text($("voiceSaveMsg"), "Fehler: " + (err && err.message ? err.message : "Entfernen fehlgeschlagen"));
    }
  }

  /* ------------------------------------------------------------------ CONTROLS */
  let bannerTimer = null;
  function showBanner(msg) {
    const el = $("errorBanner");
    if (!el) return;
    text($("errorBannerText"), msg);
    el.hidden = false;
    if (bannerTimer) clearTimeout(bannerTimer);
    bannerTimer = setTimeout(() => { el.hidden = true; }, 7000);
  }

  async function toggleMute() {
    try {
      const target = !(S.status && S.status.muted);
      const res = await api("/v1/voice/mute", { method: "POST", body: { muted: target } });
      if (res && res.status) applyStatus(res.status, {});
      else if (S.status) { S.status.muted = target; renderMuteButton(S.status); }
      pollStatus();
    } catch (err) {
      if (err && err.code !== "unauthorized") showBanner("Stummschaltung fehlgeschlagen: " + err.message);
    }
  }

  async function interrupt() {
    try {
      const res = await api("/v1/voice/interrupt", { method: "POST", body: {} });
      if (res && res.status) applyStatus(res.status, {});
      S.lastInterruptAt = Date.now();
      renderState();
      pollStatus();
    } catch (err) {
      if (err && err.code !== "unauthorized") showBanner("Unterbrechen fehlgeschlagen: " + err.message);
    }
  }

  async function setPtt(pressed) {
    if (S.pttDown === pressed) return;
    S.pttDown = pressed;
    const btn = $("pttBtn");
    if (btn) btn.classList.toggle("is-down", pressed);
    try {
      const res = await api("/v1/voice/ptt", { method: "POST", body: { pressed } });
      if (res && res.status) applyStatus(res.status, {});
    } catch (err) {
      S.pttDown = false;
      if (btn) btn.classList.remove("is-down");
      if (err && err.code !== "unauthorized") showBanner("Push-to-Talk fehlgeschlagen: " + err.message);
    }
  }

  async function askText(ev) {
    ev.preventDefault();
    const input = $("askInput");
    if (!input) return;
    const value = input.value.trim();
    if (!value) return;
    const btn = $("askBtn");
    if (btn) btn.disabled = true;
    try {
      await api("/v1/voice/ask", { method: "POST", body: { text: value } });
      input.value = "";
    } catch (err) {
      if (err && err.code !== "unauthorized") showBanner("Textfrage fehlgeschlagen: " + err.message);
    } finally {
      if (btn) btn.disabled = false;
      pollStatus();
    }
  }

  function bindControls() {
    const mute = $("muteBtn");
    if (mute) mute.addEventListener("click", toggleMute);
    const intr = $("interruptBtn");
    if (intr) intr.addEventListener("click", interrupt);
    const ptt = $("pttBtn");
    if (ptt) {
      ptt.addEventListener("pointerdown", (e) => {
        if (ptt.disabled) return;
        try { ptt.setPointerCapture(e.pointerId); } catch (_) {}
        setPtt(true);
      });
      const up = () => { if (S.pttDown) setPtt(false); };
      ptt.addEventListener("pointerup", up);
      ptt.addEventListener("pointercancel", up);
      ptt.addEventListener("lostpointercapture", up);
      ptt.addEventListener("keydown", (e) => {
        if ((e.key === " " || e.key === "Enter") && !e.repeat) { e.preventDefault(); setPtt(true); }
      });
      ptt.addEventListener("keyup", (e) => {
        if (e.key === " " || e.key === "Enter") { e.preventDefault(); setPtt(false); }
      });
    }
    const form = $("askForm");
    if (form) form.addEventListener("submit", askText);
    const echoBtn = $("echoHalfDuplexBtn");
    if (echoBtn) echoBtn.addEventListener("click", toggleEchoHalfDuplex);
    const refresh = $("refreshDevicesBtn");
    if (refresh) refresh.addEventListener("click", async () => {
      setDeviceMsg("Lade Audiogeräte …", "");
      await refreshDevices(false);
      if (S.devices) setDeviceMsg("Audiogeräte aktualisiert.", "ok");
    });
    const inSel = $("inputSelect");
    if (inSel) inSel.addEventListener("change", () => switchDevice("input_device", inSel.value, inSel));
    const outSel = $("outputSelect");
    if (outSel) outSel.addEventListener("change", () => switchDevice("output_device", outSel.value, outSel));
    const clearLog = $("clearLogBtn");
    if (clearLog) clearLog.addEventListener("click", () => { S.events = []; renderEventLog(); });
    const dismiss = $("errorDismiss");
    if (dismiss) dismiss.addEventListener("click", () => { const b = $("errorBanner"); if (b) b.hidden = true; });
    const voiceSel = $("voiceProfileSelect");
    if (voiceSel) voiceSel.addEventListener("change", () => {
      const settings = voiceSettings();
      const prof = voiceSel.value;
      const speeds = settings.voice_speeds || {};
      const speed = Number.isFinite(Number(speeds[prof]))
        ? Number(speeds[prof])
        : (Number.isFinite(Number(settings.tts_speed)) ? Number(settings.tts_speed) : 1);
      const speedInput = $("voiceSpeedInput");
      if (speedInput) speedInput.value = String(clamp(speed, 0.5, 2));
      text($("voiceSpeedValue"), fmtSpeed(speed));
      updateVoiceSpeedNote();
      runPronPreview();
    });
    const voiceSpeed = $("voiceSpeedInput");
    if (voiceSpeed) voiceSpeed.addEventListener("input", () => {
      const v = clamp(parseFloat(voiceSpeed.value) || 1, 0.5, 2);
      text($("voiceSpeedValue"), fmtSpeed(v));
      text($("voiceSaveMsg"), "Ungespeicherte Aenderung: Speichern druecken.");
    });
    const pauseInput = $("sentencePauseInput");
    if (pauseInput) pauseInput.addEventListener("input", () => {
      const v = Math.round(clamp(parseFloat(pauseInput.value) || 0, 0, 600));
      text($("sentencePauseValue"), v + " ms");
      text($("voiceSaveMsg"), "Ungespeicherte Aenderung: Speichern druecken.");
    });
    const saveBtn = $("saveVoiceBtn");
    if (saveBtn) saveBtn.addEventListener("click", saveVoiceSettings);
    const resetBtn = $("resetVoiceBtn");
    if (resetBtn) resetBtn.addEventListener("click", resetVoiceSettings);
    const previewBtn = $("pronPreviewBtn");
    if (previewBtn) previewBtn.addEventListener("click", runPronPreview);
    const previewInput = $("pronPreviewInput");
    if (previewInput) previewInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) { e.preventDefault(); runPronPreview(); }
    });
    const dictForm = $("dictForm");
    if (dictForm) dictForm.addEventListener("submit", addDictEntry);
    const dictTable = $("dictTable");
    if (dictTable) dictTable.addEventListener("click", removeDictEntry);
    const authForm = $("authForm");
    if (authForm) authForm.addEventListener("submit", (e) => {
      e.preventDefault();
      const inp = $("tokenInput");
      if (inp) { saveToken(inp.value); inp.value = ""; }
    });
  }

  /* ------------------------------------------------------------------ BOOT */
  function boot() {
    if (!S.token) { showAuth("Kein Token vorhanden. Bitte das lokale Voice-Token eingeben."); return; }
    if (!S.started) {
      S.started = true;
      renderEventLog();
      renderMic();
      decayPeak();
      setConnection("connecting", "Verbinde…");
    }
    connectEvents();
    pollStatus();
    loadBuiltinDictionary();
    refreshDevices(true);
    if (!S.pollTimer) S.pollTimer = setInterval(pollStatus, 1000);
    if (!S.deviceTimer) S.deviceTimer = setInterval(() => refreshDevices(true), 5000);
  }

  function init() {
    initToken();
    bindControls();
    renderEventLog();
    renderMic();
    if (S.token) boot();
    else showAuth("Kein Token im URL-Fragment gefunden. Bitte das lokale Voice-Token eingeben.");
    window.addEventListener("hashchange", () => {
      if (location.hash.includes("token=")) {
        initToken();
        if (S.token) boot();
      }
    });
  }

  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", init);
  else init();
})();
