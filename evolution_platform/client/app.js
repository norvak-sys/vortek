(() => {
  "use strict";

  const cfg = window.__EVOLUTION_PLATFORM__ || {};
  const BASE = cfg.baseUrl || "";
  const TOKEN = cfg.token || "";

  const SIMULATED_DEVICES = [
    {
      device_id: "windows-master-hud",
      device_type: "windows_hud",
      display_name: "Master Desktop HUD",
      trust_zone: "loopback",
      max_risk_tier: 3,
      capabilities: ["display", "text_input", "voice_in", "voice_out", "approval_tier3"],
    },
    {
      device_id: "wallpaper-master-j04",
      device_type: "wallpaper_engine",
      display_name: "Wallpaper Engine J04",
      trust_zone: "loopback",
      max_risk_tier: 0,
      capabilities: ["display", "ambient_presence", "telemetry_brief"],
    },
    {
      device_id: "phone-robin-sim",
      device_type: "smartphone_web",
      display_name: "Smartphone Client (Sim)",
      trust_zone: "lan",
      max_risk_tier: 2,
      capabilities: ["display", "text_input", "push_alerts", "approval_tier2"],
    },
    {
      device_id: "nexus-desk-sim",
      device_type: "nexus_simulated",
      display_name: "Nexus Desk 800x480 (Sim)",
      trust_zone: "lan",
      max_risk_tier: 1,
      capabilities: ["display", "presence_ring", "telemetry_brief", "quick_button"],
    },
  ];

  let activeDevice = SIMULATED_DEVICES[0];
  let latestSharedState = null;
  let latestCompact = null;

  const $ = (id) => document.getElementById(id);

  function applyBrand(brandCfg) {
    if (!brandCfg || !brandCfg.brand) return;
    const b = brandCfg.brand;
    const c = b.colors || {};
    const root = document.documentElement;
    if (c.background) root.style.setProperty("--bg", c.background);
    if (c.surface) root.style.setProperty("--surface", c.surface);
    if (c.accent) root.style.setProperty("--accent", c.accent);
    if (c.on_surface) root.style.setProperty("--text", c.on_surface);
    const assistantName = brandCfg.products?.assistant?.display_name || "Assistent";
    $("brandTitle").textContent = `${b.display_name} · ${assistantName}`;
    $("brandSubline").textContent = `${b.organization} · ${cfg.proto || "evolution.platform.v1"} (${cfg.version || "e06a"})`;
    document.title = `${b.display_name} · Multi-Device Client`;
  }

  async function api(path, method = "GET", body = null) {
    const opts = {
      method,
      headers: {
        Authorization: `Bearer ${TOKEN}`,
        Accept: "application/json",
      },
    };
    if (body !== null) {
      opts.headers["Content-Type"] = "application/json; charset=utf-8";
      opts.body = JSON.stringify(body);
    }
    const resp = await fetch(`${BASE}${path}`, opts);
    const data = await resp.json().catch(() => ({}));
    return { status: resp.status, ok: resp.ok, data };
  }

  function renderDeviceTabs() {
    const container = $("deviceTabs");
    container.textContent = "";
    for (const dev of SIMULATED_DEVICES) {
      const btn = document.createElement("button");
      btn.textContent = `${dev.display_name} [${dev.device_id}]`;
      if (dev.device_id === activeDevice.device_id) btn.classList.add("active");
      btn.addEventListener("click", () => selectDevice(dev));
      container.appendChild(btn);
    }
  }

  async function selectDevice(dev) {
    activeDevice = dev;
    renderDeviceTabs();
    $("activeDeviceBadge").textContent = `${dev.device_id} · Tier ${dev.max_risk_tier}`;
    $("deviceStage").dataset.deviceType = dev.device_type;
    $("stageDeviceLabel").textContent = `${dev.display_name} (${dev.device_type} · ${dev.trust_zone})`;
    await api("/v1/platform/devices/register", "POST", { ...dev, connected: true });
    await api("/v1/platform/operating-state", "POST", { active_device_id: dev.device_id });
    if (latestSharedState) renderSharedState(latestSharedState, latestCompact);
  }

  function renderSharedState(shared, compact, capMatrix = null) {
    if (!shared) return;
    latestSharedState = shared;
    latestCompact = compact || null;

    const op = shared.operating_state || {};
    $("presenceDot").dataset.presence = shared.presence;
    $("presenceBadge").textContent = shared.presence;
    $("stagePresence").textContent = `${shared.presence} · ${op.power_profile}/${op.connectivity_mode}`;
    $("stateVersionPill").textContent = `v${shared.state_version}`;
    $("stageHeadline").textContent = shared.headline || "Bereit";

    const tb = shared.telemetry_brief;
    if (tb && tb.live) {
      $("stageTelemetry").textContent =
        `LIVE (${tb.source}) · CPU ${tb.cpu_pct ?? "–"}% · GPU ${tb.gpu_temp_c ?? "–"}°C · RAM ${tb.ram_pct ?? "–"}% · VRAM ${tb.vram_used_mb ?? "–"}/${tb.vram_total_mb ?? "–"} MB`;
    } else {
      $("stageTelemetry").textContent = "OFFLINE · Keine Live-Telemetrie (kein Demo-Fake)";
    }

    if (activeDevice.device_type === "nexus_simulated" && compact) {
      $("stagePreview").textContent = JSON.stringify(compact);
    } else {
      $("stagePreview").textContent =
        shared.last_answer_preview || "Bereit für Live-Anfragen über alle verbundenen Geräte.";
    }

    const compactStr = JSON.stringify(compact || {});
    const compactBytes = new TextEncoder().encode(compactStr).length;
    $("compactBytesPill").textContent = `Nexus: ${compactBytes} B`;
    $("compactBytesPill").className = `pill ${compactBytes < 1024 ? "ok" : "err"}`;
    $("stageCompactMeta").textContent = `Kompakt-Budget: ${compactBytes} / 1024 Bytes (${compactBytes < 1024 ? "OK" : "ÜBERSCHRITTEN"})`;
    $("stageTraceMeta").textContent = `Trace: ${shared.last_trace_id || "–"} · Aktiv: ${shared.active_device_id}`;

    for (const btn of $("powerButtons").querySelectorAll("button")) {
      btn.classList.toggle("active", btn.dataset.power === op.power_profile);
    }
    for (const btn of $("connButtons").querySelectorAll("button")) {
      btn.classList.toggle("active", btn.dataset.conn === op.connectivity_mode);
    }
    const ov = op.overlays || {};
    for (const btn of $("overlayButtons").querySelectorAll("button")) {
      btn.classList.toggle("active", Boolean(ov[btn.dataset.overlay]));
    }

    if (capMatrix) {
      const box = $("capMatrix");
      box.textContent = "";
      for (const [k, v] of Object.entries(capMatrix)) {
        const chip = document.createElement("span");
        chip.className = `cap-chip ${v ? "on" : "off"}`;
        chip.textContent = `${k}: ${v ? "AN" : "AUS"}`;
        box.appendChild(chip);
      }
    }
  }

  function renderStatus(statusData) {
    if (!statusData) return;
    if (statusData.shared_ui_state) {
      renderSharedState(
        statusData.shared_ui_state,
        latestCompact,
        statusData.capability_matrix
      );
    }

    // Ressourcen
    const res = statusData.resources || {};
    const ram = res.ram || {};
    const gpu = res.gpu || {};
    const ol = res.ollama || {};
    const mGrid = $("resourceMetrics");
    mGrid.textContent = "";
    const metrics = [
      ["CPU", `${res.cpu_pct ?? "–"} %`],
      ["RAM", `${ram.used_mb ?? "–"}/${ram.total_mb ?? "–"} MB`],
      ["GPU VRAM", `${gpu.vram_used_mb ?? "–"}/${gpu.vram_total_mb ?? "–"} MB`],
      ["KI-VRAM", `${ol.ai_vram_mb ?? 0} MB`],
      ["Gaming (P0)", res.gaming_active ? "AKTIV" : "AUS"],
      ["Leases", `${(res.active_leases || []).length}`],
    ];
    for (const [k, v] of metrics) {
      const box = document.createElement("div");
      box.className = "metric-box";
      const kd = document.createElement("div");
      kd.className = "k";
      kd.textContent = k;
      const vd = document.createElement("div");
      vd.className = "v";
      vd.textContent = v;
      box.append(kd, vd);
      mGrid.appendChild(box);
    }
    $("resourceDetail").textContent = JSON.stringify(
      {
        loaded_models: ol.loaded_models || [],
        active_leases: res.active_leases || [],
        policy: res.policy || {},
      },
      null,
      2
    );

    // Komponenten
    const compList = $("componentList");
    compList.textContent = "";
    for (const c of statusData.components || []) {
      const row = document.createElement("div");
      row.className = "comp-row";
      const left = document.createElement("div");
      const title = document.createElement("strong");
      title.textContent = `${c.component_id} `;
      const meta = document.createElement("span");
      meta.className = "meta";
      meta.textContent = `${c.port ? `:${c.port}` : ""} · ${c.detail || ""}`;
      left.append(title, meta);

      const tag = document.createElement("span");
      tag.className = `tag ${c.mode}`;
      tag.textContent = `${c.mode.toUpperCase()} / ${c.health}`;
      row.append(left, tag);
      compList.appendChild(row);
    }

    // Konflikte
    const confList = $("conflictList");
    confList.textContent = "";
    const conflicts = statusData.conflicts || [];
    if (conflicts.length === 0) {
      const okRow = document.createElement("div");
      okRow.className = "comp-row";
      okRow.textContent = "Keine Laufzeitkonflikte in den 7 geprüften Problemklassen.";
      confList.appendChild(okRow);
    } else {
      for (const cf of conflicts) {
        const row = document.createElement("div");
        row.className = "comp-row";
        const msg = document.createElement("span");
        msg.textContent = `${cf.code}: ${cf.message}`;
        const tag = document.createElement("span");
        tag.className = "tag error";
        tag.textContent = cf.severity.toUpperCase();
        row.append(msg, tag);
        confList.appendChild(row);
      }
    }
  }

  async function refreshAll() {
    const [stRes, stateRes] = await Promise.all([
      api("/v1/platform/status"),
      api("/v1/platform/state"),
    ]);
    if (stateRes.ok) {
      renderSharedState(
        stateRes.data.shared_ui_state,
        stateRes.data.compact_projection,
        stateRes.data.capability_matrix
      );
    }
    if (stRes.ok) renderStatus(stRes.data);
  }

  async function startSseLoop() {
    while (true) {
      try {
        $("ssePill").textContent = "SSE: verbinde…";
        $("ssePill").className = "pill";
        const resp = await fetch(
          `${BASE}/v1/platform/events?device_id=${encodeURIComponent(activeDevice.device_id)}`,
          {
            headers: {
              Authorization: `Bearer ${TOKEN}`,
              Accept: "text/event-stream",
            },
          }
        );
        if (!resp.ok || !resp.body) throw new Error(`HTTP ${resp.status}`);
        $("ssePill").textContent = "SSE: LIVE";
        $("ssePill").className = "pill ok";

        const reader = resp.body.getReader();
        const dec = new TextDecoder("utf-8");
        let buf = "";
        while (true) {
          const { done, value } = await reader.read();
          if (done) break;
          buf += dec.decode(value, { stream: true });
          const frames = buf.split("\n\n");
          buf = frames.pop() || "";
          for (const frame of frames) {
            const dataLine = frame
              .split("\n")
              .find((l) => l.startsWith("data: "));
            if (!dataLine) continue;
            try {
              const ev = JSON.parse(dataLine.slice(6));
              const pl = ev.payload || {};
              // Ereignisgesteuert statt Polling: Sprach- und Textturns melden sich hier.
              if (String(ev.type || "").startsWith("conversation.")) refreshRouting();
              if (pl.shared_ui_state) {
                renderSharedState(pl.shared_ui_state, pl.compact, pl.capability_matrix);
              }
            } catch (_) {}
          }
        }
      } catch (_) {
        $("ssePill").textContent = "SSE: getrennt";
        $("ssePill").className = "pill err";
        await new Promise((r) => setTimeout(r, 2500));
      }
    }
  }

  function wireEvents() {
    $("powerButtons").addEventListener("click", async (ev) => {
      const btn = ev.target.closest("button[data-power]");
      if (!btn) return;
      $("stateError").hidden = true;
      const r = await api("/v1/platform/operating-state", "POST", {
        power_profile: btn.dataset.power,
      });
      if (!r.ok) {
        $("stateError").textContent = `Abgelehnt: ${(r.data.errors || []).join(", ")}`;
        $("stateError").hidden = false;
      } else {
        await refreshAll();
      }
    });

    $("connButtons").addEventListener("click", async (ev) => {
      const btn = ev.target.closest("button[data-conn]");
      if (!btn) return;
      $("stateError").hidden = true;
      await api("/v1/platform/operating-state", "POST", {
        connectivity_mode: btn.dataset.conn,
      });
      await refreshAll();
    });

    $("overlayButtons").addEventListener("click", async (ev) => {
      const btn = ev.target.closest("button[data-overlay]");
      if (!btn) return;
      $("stateError").hidden = true;
      const key = btn.dataset.overlay;
      const cur = Boolean(latestSharedState?.operating_state?.overlays?.[key]);
      const r = await api("/v1/platform/operating-state", "POST", {
        overlays: { [key]: !cur },
      });
      if (!r.ok) {
        $("stateError").textContent = `Invariante verletzt: ${(r.data.errors || []).join(", ")}`;
        $("stateError").hidden = false;
      } else {
        await refreshAll();
      }
    });

    $("btnUnloadModels").addEventListener("click", async () => {
      await api("/v1/platform/models/unload", "POST", {});
      await refreshAll();
    });

    $("btnRestoreModel").addEventListener("click", async () => {
      await api("/v1/platform/models/restore", "POST", {});
      await refreshAll();
    });

    $("btnRefreshStatus").addEventListener("click", () => Promise.all([refreshAll(), refreshRouting()]));

    $("askForm").addEventListener("submit", async (ev) => {
      ev.preventDefault();
      const q = $("askInput").value.trim();
      if (!q) return;
      $("askSubmit").disabled = true;
      $("askRouteBadge").textContent = "denkt…";
      const r = await api("/v1/platform/ask", "POST", {
        prompt: q,
        device_id: activeDevice.device_id,
      });
      $("askSubmit").disabled = false;
      if (r.ok) {
        $("askRouteBadge").textContent = `${r.data.route || "e05"} · ${r.data.elapsed_ms} ms`;
        $("askMeta").textContent =
          `${r.data.routing ? `${r.data.routing.providerClass === "cloud" ? "Cloud" : "Lokal"}${r.data.routing.provider ? " · " + r.data.routing.provider : ""} · ${r.data.routing.reasonText || r.data.routing.reason} · ` : ""}Modell: ${r.data.model || "nativ"} · Trace: ${r.data.trace?.trace_id} · Gerät: ${activeDevice.device_id}`;
        $("askReply").textContent = r.data.reply || "";
        $("askInput").value = "";
      } else {
        $("askRouteBadge").textContent = r.data.error === "mode_blocked" ? "NICHT FREIGEGEBEN" : "OFFLINE";
        $("askMeta").textContent = `Fehler (${r.status}): ${r.data.detail && r.data.error === "mode_blocked" ? r.data.detail : r.data.error || "gateway_unavailable"} · Demo-Fallback: AUS`;
        $("askReply").textContent =
          "Das isolierte E05-Gateway ist derzeit nicht erreichbar. Es werden keine erfundenen Demo-Antworten angezeigt.";
      }
      await refreshAll();
    });
  }

  function renderRouting(r) {
    const d = r.data || {};
    const usable = r.ok && d.available === true;
    for (const id of ["consentGrant", "consentRevoke"]) $(id).disabled = !usable || !d.cloud_configured;
    for (const btn of $("routingModes").querySelectorAll("button")) {
      btn.disabled = !usable;
      btn.classList.toggle("active", usable && btn.dataset.mode === d.mode);
      btn.setAttribute("aria-pressed", String(usable && btn.dataset.mode === d.mode));
    }
    if (!usable) {
      $("routingBadge").textContent = "LOKAL";
      $("routingSummary").textContent = r.ok ? "Gateway ohne Hybrid-Routing: alles bleibt lokal." : "Gateway nicht erreichbar.";
      $("routingLast").textContent = "";
      $("routingProviders").textContent = "";
      $("routingResources").textContent = "";
      return;
    }
    const granted = d.cloud_consent === "granted";
    const cloudPossible = d.cloud_configured && d.mode !== "local" && granted;
    $("consentGrant").classList.toggle("active", granted);
    $("routingBadge").textContent = `${String(d.mode).toUpperCase()} · ${cloudPossible ? "CLOUD MÖGLICH" : "NUR LOKAL"}`;
    $("routingSummary").textContent = !d.cloud_configured
      ? "Cloud ist in der Gateway-Konfiguration nicht aktiviert."
      : granted
        ? "Cloud-Freigabe erteilt. Sensibles, Memory und Projektwissen bleiben trotzdem lokal."
        : "Keine Cloud-Freigabe: Gesprochenes bleibt lokal.";
    const l = d.last_route;
    $("routingLast").textContent = l
      ? `Letzte Route (${l.path === "voice" ? "Sprache" : "API"}): ${l.provider_class === "cloud" ? "Cloud" : l.provider_class === "none" ? "abgelehnt" : "Lokal"}${l.provider ? " · " + l.provider : ""}${l.model ? " · " + l.model : ""} · ${l.reason}`
      : "Noch keine Route in dieser Sitzung.";
    $("routingProviders").textContent =
      d.providers.map((p) => `${p.name}: ${p.connection}${p.key_required ? (p.key_present ? ", Schlüssel vorhanden" : ", Schlüssel fehlt") : ""}`).join(" · ") +
      ` · Anfragen heute: ${d.requests_today ?? "–"}/${d.daily_request_limit ?? "–"}`;
    const res = d.resources;
    $("routingResources").textContent = res
      ? `Lokales Modell: ${res.selected_model || "–"} · Geladen: ${res.loaded_models.map((m) => `${m.name} (${Math.round(m.vram_mb)} MiB)`).join(", ") || "nichts"}` +
        ` · Grafikspeicher frei: ${res.gpu.vram_free_mb ?? "–"} MiB · RAM frei: ${res.ram_available_mb ?? "–"} MiB`
      : "Ressourcenstatus nicht lesbar.";
  }

  async function refreshRouting() {
    renderRouting(await api("/v1/platform/routing"));
  }

  async function selectRouting(selection) {
    await api("/v1/platform/routing", "POST", selection);
    await refreshRouting();
  }

  applyBrand(cfg.brand);
  $("routingModes").addEventListener("click", (ev) => {
    const btn = ev.target.closest("button[data-mode]");
    if (btn) selectRouting({ mode: btn.dataset.mode });
  });
  $("consentGrant").addEventListener("click", () => selectRouting({ cloud_consent: true }));
  $("consentRevoke").addEventListener("click", () => selectRouting({ cloud_consent: false }));
  refreshRouting();
  renderDeviceTabs();
  wireEvents();
  selectDevice(activeDevice).then(() => refreshAll());
  startSseLoop();
})();
