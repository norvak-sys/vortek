// FERRUM V03 · three original Canvas 2D visual languages
// No external assets, libraries or network requests.
// V03: time-based smooth animation, smoothed audio sync, activation pulse,
// render profiles (PERFORMANCE/BALANCED/ECO/GAMING/CUSTOM) and strict
// visibility handling. Keyboard focus NEVER pauses or throttles rendering;
// only a hidden/minimized tab or an invisible active canvas pauses.

import {
  computeLatticeEnergy,
  radialDeformation,
  latticePlan,
  normalizeRenderProfile,
  DEFAULT_RENDER_PROFILE,
  DEFAULT_GAMING_FPS,
  DEFAULT_CUSTOM_FPS,
  BAND_COUNT,
} from './lattice.js';

const TAU = Math.PI * 2;
const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));
const FOCUS_TIMES = { industrial: 3.2, neural: 2.4, command: 2.8 };

export const NEURAL_CAPTIONS = {
  idle: 'Ein ruhiges Feld. Warte auf ein Wort.',
  listening: 'Das Feld öffnet sich. Ich höre zu.',
  thinking: 'Schichten ordnen sich. Ich denke nach.',
  tool: 'Ein Werkzeug prüft die Signatur.',
  speaking: 'Die Antwort schwingt nach außen.',
  follow_up: 'Das Feld bleibt offen. Eine Folgefrage ist willkommen.',
  interrupted: 'Sofort unterbrochen. Das Feld zieht sich zusammen.',
  muted: 'Stummgeschaltet. Das Mikrofon ruht.',
  approval: 'Ein Vorschlag wartet auf deine Freigabe.',
  success: 'Klarheit. Der Schritt ist abgeschlossen.',
  error: 'Eine Störung im Feld. Etwas ist nicht verifiziert.',
  offline: 'Nur ein schwaches Echo. Die Stimme ruht.',
  gaming: 'Minimale Präsenz. Das Feld bleibt leise.',
};

const IND_COLORS = {
  idle: '#d9d2bf', listening: '#ff9a52', thinking: '#ff6b1a', tool: '#ffc247',
  speaking: '#ffb37a', follow_up: '#ffd29a', approval: '#ffd166', success: '#9fd67a',
  error: '#ff5347', interrupted: '#ff7868', muted: '#7e8785', offline: '#7f8c89',
  gaming: '#a9b8ae',
};
const NEURAL_COLORS = {
  idle: '#7fe5cf', listening: '#98f7e5', thinking: '#ffc77d', tool: '#8fd4ff',
  speaking: '#ddfff6', follow_up: '#b6f2e4', approval: '#ffbd68', success: '#c8f08e',
  error: '#ff7f8c', interrupted: '#ff8b93', muted: '#6f8783', offline: '#5f8a8e',
  gaming: '#7fb09f',
};
const CMD_COLORS = {
  idle: '#c8ff3d', listening: '#55d7e8', thinking: '#c8ff3d', tool: '#55d7e8',
  speaking: '#eaffc2', follow_up: '#a9e8c8', approval: '#ffc247', success: '#9fd67a',
  error: '#ff5c5c', interrupted: '#ff8f6b', muted: '#7e8c7e', offline: '#7e8c7e',
  gaming: '#9db8a5',
};
const COLOR_MAPS = { industrial: IND_COLORS, neural: NEURAL_COLORS, command: CMD_COLORS };

function rgb(hex) {
  const clean = hex.replace('#', '');
  const full = clean.length === 3 ? clean.split('').map((c) => c + c).join('') : clean;
  const n = parseInt(full, 16);
  return [(n >> 16) & 255, (n >> 8) & 255, n & 255];
}
function rgbaFromRgb([r, g, b], alpha) {
  return `rgba(${Math.round(r)},${Math.round(g)},${Math.round(b)},${alpha})`;
}
function lerpRgb(cur, target, k) {
  return [
    cur[0] + (target[0] - cur[0]) * k,
    cur[1] + (target[1] - cur[1]) * k,
    cur[2] + (target[2] - cur[2]) * k,
  ];
}

/** Visual energy derived from assistant state plus real/synthetic audio level. */
function energy(state, t, audio) {
  return computeLatticeEnergy(state, t, audio);
}

function neutralAudio() {
  return { level: 0, bass: 0, mid: 0, treble: 0, bands: new Array(BAND_COUNT).fill(0), bars: new Array(BAND_COUNT).fill(0), engineAudio: true, fresh: false, source: 'voice-none' };
}

export function createVisuals({ getState, getAudio, getPayload, onTick }) {
  const reduceMotion = window.matchMedia?.('(prefers-reduced-motion: reduce)').matches ?? false;
  let concept = 'industrial';
  let raf = 0;
  let timer = 0;
  let running = false;
  let lastT = performance.now();
  let elapsed = 0;
  let nextDrawAt = 0;
  let frameAccum = 0;
  let lastLoopAt = 0;
  let frames = 0;
  let fpsWindow = performance.now();
  let fps = 0;
  let drawnFrames = 0;
  let skippedFrames = 0;
  let lastState = null;
  let mode = 'performance';
  let targetFps = 60;
  let paused = false;
  let renderProfile = DEFAULT_RENDER_PROFILE;
  let gamingFps = DEFAULT_GAMING_FPS;
  let customFps = DEFAULT_CUSTOM_FPS;
  let stateChangedAt = -10;

  // Smoothed animation state (all values ease toward their target; no jumps).
  const colorNow = {
    industrial: rgb(IND_COLORS.idle),
    neural: rgb(NEURAL_COLORS.idle),
    command: rgb(CMD_COLORS.idle),
  };
  let energySmooth = 0;
  let rotorSpeed = 0.14;
  let rotorAngle = 0;
  let scanAngle = 0;
  let scanSpeed = 0.12;
  let ringAngle = 0;
  let ringSpeed = -0.16;
  let commandSweep = 0;
  let commandSweepSpeed = 1.15;
  const audioSmooth = neutralAudio();
  const frameSamples = [];
  const drawSamples = [];
  let lastSampleAt = 0;

  const nodes = {};
  const visibility = {};
  const commandHist = { cpu: [], gpu: [], ram: [], lastPush: -10, lastPayload: null };

  function setup(id) {
    const canvas = document.getElementById(id);
    const ctx = canvas?.getContext('2d');
    if (!canvas || !ctx) return null;
    const node = { canvas, ctx, w: 0, h: 0, dpr: 1 };
    nodes[id] = node;
    const host = canvas.parentElement || canvas;
    if ('ResizeObserver' in window) {
      const ro = new ResizeObserver(() => resizeOne(id));
      ro.observe(host);
    }
    window.addEventListener('resize', () => { resizeOne(id); wake(); }, { passive: true });
    return node;
  }

  function resizeOne(id) {
    const node = nodes[id];
    if (!node) return;
    const rect = node.canvas.getBoundingClientRect();
    if (rect.width < 2 || rect.height < 2) return;
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const pw = Math.round(rect.width * dpr);
    const ph = Math.round(rect.height * dpr);
    if (node.canvas.width !== pw || node.canvas.height !== ph) {
      node.canvas.width = pw;
      node.canvas.height = ph;
    }
    node.w = rect.width;
    node.h = rect.height;
    node.dpr = dpr;
    node.ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  }

  setup('canvas-industrial');
  setup('canvas-neural');
  setup('canvas-command');

  if ('IntersectionObserver' in window) {
    const io = new IntersectionObserver((entries) => {
      for (const entry of entries) {
        if (entry.target?.id) visibility[entry.target.id] = entry.isIntersecting;
      }
      wake();
    }, { threshold: 0.01 });
    Object.values(nodes).forEach((node) => io.observe(node.canvas));
  }

  // Only tab visibility (hidden/minimized/fully occluded in Chrome) pauses.
  // focus/blur are intentionally never observed: a visible window keeps its
  // full frame rate without keyboard focus (second monitor, wallpaper).
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) {
      clearScheduled();
      paused = true;
      setRenderMode('hidden', 0);
    } else {
      paused = false;
      lastT = performance.now();
      nextDrawAt = lastT;
      wake();
    }
  });

  // ------------------------------------------------------------------ A
  function drawIndustrial(node, t, dt, state, audio, lowDetail, color, lvl, activation) {
    const { ctx, w, h } = node;
    if (w < 10 || h < 10) return;
    const active = ['thinking', 'tool', 'speaking', 'listening', 'follow_up', 'error'].includes(state);
    const rgbColor = color;

    const bg = ctx.createLinearGradient(0, 0, 0, h);
    bg.addColorStop(0, '#0e1214');
    bg.addColorStop(1, '#090b0c');
    ctx.fillStyle = bg;
    ctx.fillRect(0, 0, w, h);

    // fine engineering grid
    ctx.save();
    ctx.strokeStyle = 'rgba(226,214,188,0.04)';
    ctx.lineWidth = 1;
    ctx.beginPath();
    for (let x = 30; x < w; x += 30) { ctx.moveTo(x + 0.5, 0); ctx.lineTo(x + 0.5, h); }
    for (let y = 30; y < h; y += 30) { ctx.moveTo(0, y + 0.5); ctx.lineTo(w, y + 0.5); }
    ctx.stroke();
    ctx.restore();

    const jitterX = state === 'error' ? Math.sin(t * 47) * 2.2 : 0;
    const jitterY = state === 'error' ? Math.cos(t * 39) * 1.6 : 0;
    const cx = w / 2 + jitterX;
    const cy = h / 2 + jitterY;
    const R = Math.min(w * 0.40, h * 0.41);

    ctx.save();
    ctx.translate(cx, cy);

    // stationary outer tick scale
    for (let i = 0; i < 72; i += 1) {
      const a = (i / 72) * TAU - Math.PI / 2;
      const major = i % 6 === 0;
      const r1 = R * 1.085 - (major ? 10 : 5);
      const r2 = R * 1.085;
      ctx.strokeStyle = rgbaFromRgb(rgb('#d9d2bf'), major ? 0.52 : 0.2);
      ctx.lineWidth = major ? 1.5 : 1;
      ctx.beginPath();
      ctx.moveTo(Math.cos(a) * r1, Math.sin(a) * r1);
      ctx.lineTo(Math.cos(a) * r2, Math.sin(a) * r2);
      ctx.stroke();
    }
    ctx.font = '9px "Cascadia Mono", Consolas, monospace';
    ctx.fillStyle = 'rgba(217,210,191,0.42)';
    ctx.textAlign = 'center';
    ctx.textBaseline = 'middle';
    ['00', '25', '50', '75'].forEach((label, i) => {
      const a = (i / 4) * TAU - Math.PI / 2;
      ctx.fillText(label, Math.cos(a) * R * 1.16, Math.sin(a) * R * 1.16);
    });

    // rotating scanner wedge (time-integrated angle, eased speed)
    ctx.save();
    ctx.rotate(scanAngle);
    ctx.beginPath();
    ctx.moveTo(0, 0);
    ctx.arc(0, 0, R * 0.975, -0.42, 0);
    ctx.closePath();
    const sweep = ctx.createRadialGradient(0, 0, R * 0.1, 0, 0, R);
    sweep.addColorStop(0, rgbaFromRgb(rgbColor, 0));
    sweep.addColorStop(1, rgbaFromRgb(rgbColor, state === 'error' ? 0.17 : 0.1));
    ctx.fillStyle = sweep;
    ctx.fill();
    ctx.restore();

    // segmented rotation ring
    ctx.save();
    ctx.rotate(ringAngle);
    ctx.strokeStyle = rgbaFromRgb(rgbColor, 0.82);
    ctx.lineWidth = 2;
    for (let i = 0; i < 6; i += 1) {
      ctx.beginPath();
      ctx.arc(0, 0, R * 0.975, (i / 6) * TAU + 0.12, (i / 6) * TAU + 0.76);
      ctx.stroke();
    }
    ctx.restore();

    // counter-rotating dashed reference ring
    ctx.save();
    ctx.rotate(-ringAngle * 0.5 - t * 0.04);
    ctx.setLineDash([3, 7]);
    ctx.strokeStyle = 'rgba(217,210,191,0.28)';
    ctx.lineWidth = 1;
    ctx.beginPath();
    ctx.arc(0, 0, R * 0.86, 0, TAU);
    ctx.stroke();
    ctx.setLineDash([]);
    ctx.restore();

    // energy ring
    ctx.beginPath();
    ctx.arc(0, 0, R * (0.785 + lvl * 0.05), 0, TAU);
    ctx.strokeStyle = rgbaFromRgb(rgbColor, 0.18 + lvl * 0.42);
    ctx.lineWidth = 1.2;
    ctx.stroke();

    // activation pulse: visible expanding ring on state/wake changes
    if (activation > 0.01) {
      const p = 1 - activation;
      ctx.beginPath();
      ctx.arc(0, 0, R * (0.55 + p * 0.72), 0, TAU);
      ctx.strokeStyle = rgbaFromRgb(rgbColor, activation * 0.7);
      ctx.lineWidth = 2.5 * activation + 0.5;
      ctx.stroke();
    }

    // inner glass guides
    ctx.strokeStyle = 'rgba(226,214,188,0.07)';
    ctx.lineWidth = 1;
    for (const f of [0.58, 0.36]) {
      ctx.beginPath();
      ctx.arc(0, 0, R * f, 0, TAU);
      ctx.stroke();
    }

    // radial sparks while reasoning or speaking
    if (active) {
      const sparkCount = lowDetail ? 8 : 24;
      for (let i = 0; i < sparkCount; i += 1) {
        const a = i * 2.399 + scanAngle * (0.4 + (i % 5) * 0.08);
        const cycle = ((i * 0.371 + t * (state === 'thinking' ? 0.21 : 0.13)) % 1 + 1) % 1;
        const rr = R * (0.24 + cycle * 0.84);
        ctx.globalAlpha = Math.sin(Math.PI * cycle) * 0.55;
        ctx.fillStyle = rgbaFromRgb(rgbColor, 1);
        ctx.beginPath();
        ctx.arc(Math.cos(a) * rr, Math.sin(a) * rr, i % 3 === 0 ? 2 : 1.2, 0, TAU);
        ctx.fill();
      }
      ctx.globalAlpha = 1;
    }

    // rotor: angle integrated from the smoothed speed -> steady rotation
    const rotorScale = 1 + ((state === 'speaking' || state === 'listening') ? lvl * 0.045 : 0) + activation * 0.035;
    const rHub = Math.max(11, R * 0.125);
    const rTip = R * 0.55;

    ctx.save();
    ctx.rotate(rotorAngle);
    ctx.scale(rotorScale, rotorScale);
    for (let i = 0; i < 6; i += 1) {
      ctx.save();
      ctx.rotate((i / 6) * TAU);
      ctx.beginPath();
      ctx.moveTo(rHub * 0.8, -rHub * 0.38);
      ctx.quadraticCurveTo(R * 0.34, -R * 0.22, rTip, -R * 0.07);
      ctx.quadraticCurveTo(R * 0.62, R * 0.05, rTip * 0.94, R * 0.12);
      ctx.quadraticCurveTo(R * 0.3, R * 0.11, rHub * 0.8, rHub * 0.38);
      ctx.closePath();
      const g = ctx.createLinearGradient(rHub, 0, rTip, 0);
      g.addColorStop(0, '#1a2023');
      g.addColorStop(1, rgbaFromRgb(rgbColor, state === 'error' ? 0.5 : 0.24));
      ctx.fillStyle = g;
      ctx.fill();
      ctx.strokeStyle = 'rgba(217,210,191,0.34)';
      ctx.lineWidth = 1;
      ctx.stroke();
      ctx.restore();
    }
    ctx.beginPath();
    ctx.arc(0, 0, rHub, 0, TAU);
    ctx.fillStyle = '#161b1e';
    ctx.fill();
    ctx.strokeStyle = rgbaFromRgb(rgbColor, 0.85);
    ctx.lineWidth = 1.6;
    ctx.stroke();
    ctx.beginPath();
    ctx.arc(0, 0, rHub * 0.45, 0, TAU);
    ctx.fillStyle = rgbaFromRgb(rgbColor, 0.22);
    ctx.fill();
    ctx.strokeStyle = 'rgba(217,210,191,0.4)';
    ctx.lineWidth = 1;
    ctx.stroke();
    for (let i = 0; i < 6; i += 1) {
      const a = (i / 6) * TAU;
      ctx.beginPath();
      ctx.arc(Math.cos(a) * rHub * 0.72, Math.sin(a) * rHub * 0.72, Math.max(1.2, rHub * 0.07), 0, TAU);
      ctx.fillStyle = 'rgba(217,210,191,0.5)';
      ctx.fill();
    }
    ctx.restore();

    if (state === 'muted') {
      // small muted marker: a calm, crossed microphone arc
      ctx.strokeStyle = rgbaFromRgb(rgbColor, 0.6 + 0.1 * Math.sin(t * 1.4));
      ctx.lineWidth = 1.4;
      ctx.beginPath();
      ctx.moveTo(-R * 0.1, -R * 0.3);
      ctx.lineTo(R * 0.1, -R * 0.1);
      ctx.moveTo(R * 0.1, -R * 0.3);
      ctx.lineTo(-R * 0.1, -R * 0.1);
      ctx.stroke();
    }
    if (state === 'error') {
      for (let k = 0; k < 3; k += 1) {
        const y = Math.sin(t * 13 + k * 2.1) * R * 0.68;
        ctx.fillStyle = 'rgba(255,83,71,0.14)';
        ctx.fillRect(-R * 0.9, y, R * 1.8 * (k % 2 ? 0.55 : 0.9), 1.5);
      }
    }
    ctx.restore();

    ctx.save();
    ctx.font = '9.5px "Cascadia Mono", Consolas, monospace';
    ctx.fillStyle = 'rgba(217,210,191,0.46)';
    ctx.textAlign = 'left';
    ctx.textBaseline = 'alphabetic';
    ctx.fillText(`R-01 // ${state.toUpperCase()}`, 14, h - 14);
    ctx.textAlign = 'right';
    ctx.fillText(`AUDIO ${String(Math.round((audio?.level || 0) * 100)).padStart(2, '0')}`, w - 14, h - 14);
    ctx.restore();
  }

  // ------------------------------------------------------------------ B
  function drawNeural(node, t, dt, state, audio, lowDetail, color, lvl, activation) {
    const { ctx, w, h } = node;
    if (w < 10 || h < 10) return;
    const rgbColor = color;
    const bass = clamp(audio?.bass || 0, 0, 1);
    const radial = radialDeformation(audio?.bands, 128) || radialDeformation(audio?.bars, 128);
    const realBandsActive = !!radial && (state === 'speaking' || state === 'listening' || state === 'interrupted' || state === 'follow_up')
      && audio?.fresh !== false;
    const lowPower = state === 'offline' || state === 'gaming' || state === 'muted';

    const bg = ctx.createRadialGradient(w * 0.5, h * 0.43, 0, w * 0.5, h * 0.43, Math.max(w, h) * 0.78);
    bg.addColorStop(0, '#0d2429');
    bg.addColorStop(0.48, '#071418');
    bg.addColorStop(1, '#03080a');
    ctx.fillStyle = bg;
    ctx.fillRect(0, 0, w, h);

    // drifting spores
    ctx.save();
    const sporeCount = lowDetail || lowPower ? 18 : 120;
    for (let i = 0; i < sporeCount; i += 1) {
      const sx = ((i * 97.31) % 1000) / 1000;
      const sy = ((i * 53.77) % 1000) / 1000;
      const drift = Math.sin(t * (0.08 + (i % 7) * 0.017) + i) * 0.035;
      const x = (((sx + drift + 1) % 1) * w);
      const y = ((((sy - t * 0.004 * (0.4 + (i % 5) * 0.2)) % 1) + 1) % 1) * h;
      const tw = 0.35 + 0.65 * Math.pow(0.5 + 0.5 * Math.sin(t * (0.6 + (i % 11) * 0.13) + i * 1.7), 2);
      const r = 0.6 + (i % 5) * 0.32;
      ctx.fillStyle = i % 9 === 0 ? rgbaFromRgb(rgb('#ffce8a'), 0.34 * tw) : rgbaFromRgb(rgb('#9cecd9'), 0.25 * tw);
      ctx.beginPath();
      ctx.arc(x, y, r, 0, TAU);
      ctx.fill();
    }
    ctx.restore();

    const mobile = w < 640;
    const cx = w * 0.5;
    const cy = mobile ? h * 0.48 : h * 0.44;
    const R = Math.min(w, h) * (mobile ? 0.27 : 0.3);

    // left readability vignette
    const vig = ctx.createLinearGradient(0, 0, w * 0.58, 0);
    vig.addColorStop(0, 'rgba(3,9,11,0.55)');
    vig.addColorStop(1, 'rgba(3,9,11,0)');
    ctx.fillStyle = vig;
    ctx.fillRect(0, 0, w * 0.58, h);

    // soft core glow
    const glow = ctx.createRadialGradient(cx, cy, 0, cx, cy, R * 1.95);
    const glowA = 0.07 + lvl * 0.15 + activation * 0.1;
    glow.addColorStop(0, rgbaFromRgb(rgbColor, glowA));
    glow.addColorStop(0.45, rgbaFromRgb(rgbColor, glowA * 0.35));
    glow.addColorStop(1, rgbaFromRgb(rgbColor, 0));
    ctx.fillStyle = glow;
    ctx.fillRect(cx - R * 2, cy - R * 2, R * 4, R * 4);

    // activation pulse ring in the open field
    if (activation > 0.01) {
      const p = 1 - activation;
      ctx.beginPath();
      ctx.arc(cx, cy, R * (1.05 + p * 0.9), 0, TAU);
      ctx.strokeStyle = rgbaFromRgb(rgbColor, activation * 0.5);
      ctx.lineWidth = 2 * activation + 0.4;
      ctx.stroke();
    }

    const comp = state === 'thinking' ? 0.86
      : state === 'interrupted' ? 0.74
        : state === 'offline' || state === 'muted' ? 0.9
          : state === 'gaming' ? 0.96
            : state === 'follow_up' ? 0.97
              : state === 'approval' ? 0.94 : 1;
    const contraction = state === 'interrupted'
      ? 0.9 + 0.025 * Math.sin(t * 18)
      : 1 - activation * 0.04;
    const factors = [1.34, 1.15, 0.99, 0.85, 0.72];
    const pts = 128;

    ctx.save();
    ctx.lineJoin = 'round';
    for (let m = factors.length - 1; m >= 0; m -= 1) {
      const f = factors[m];
      const col = m === 1 ? rgb('#ffce8a') : rgbColor;
      const amp = (0.045 + lvl * 0.05) * (state === 'thinking' ? 0.7 : 1)
        * (lowPower ? 0.35 : 1) * (state === 'interrupted' ? 1.4 : 1) * (1 + activation * 0.5);
      const breathe = 1 + 0.025 * Math.sin(t * 0.9 + m * 1.3) * (lowPower ? 0.4 : 1)
        + lvl * 0.05 * (m === 2 ? 1 : 0.5) + bass * 0.05 + activation * 0.05 * (m === 2 ? 1 : 0.4);
      const coords = [];
      for (let i = 0; i <= pts; i += 1) {
        const th = (i / pts) * TAU;
        let r = R * f * breathe * (
          1 + 0.055 * Math.sin(3 * th + t * 0.45 + m * 1.1)
          + amp * Math.sin(5 * th - t * 0.8 + m * 1.9)
          + amp * 0.65 * Math.sin(7 * th + t * 1.05 + m * 0.7)
        );
        if (realBandsActive) {
          const band = radial[Math.round((i / pts) * radial.length) % radial.length] || 0;
          const depth = state === 'speaking' ? 0.17 : state === 'listening' ? 0.12 : state === 'follow_up' ? 0.09 : 0.08;
          r *= 1 + band * depth * (m === 2 ? 1 : m === 3 ? 0.65 : 0.4);
        }
        if (state === 'interrupted') r *= contraction * (1 + 0.02 * Math.sin(11 * th + t * 14));
        coords.push([cx + Math.cos(th) * r, cy + Math.sin(th) * r * comp]);
      }
      const trace = () => {
        ctx.beginPath();
        coords.forEach(([x, y], i) => (i === 0 ? ctx.moveTo(x, y) : ctx.lineTo(x, y)));
        ctx.closePath();
      };
      trace();
      ctx.strokeStyle = rgbaFromRgb(col, m === 2 ? 0.2 + lvl * 0.14 + activation * 0.15 : 0.08);
      ctx.lineWidth = 7;
      ctx.stroke();
      trace();
      ctx.strokeStyle = rgbaFromRgb(col, m === 2 ? 0.86 : 0.36 + lvl * 0.12);
      ctx.lineWidth = m === 2 ? 1.6 : 1.05;
      ctx.stroke();
      for (let i = 0; i < pts; i += 9) {
        const [x, y] = coords[i];
        const tw = 0.5 + 0.5 * Math.sin(t * 1.7 + i * 0.9 + m * 2.1);
        ctx.fillStyle = rgbaFromRgb(col, 0.25 + tw * 0.55);
        ctx.beginPath();
        ctx.arc(x, y, 1 + tw * 1.2 + (m === 2 ? lvl * 1.3 : 0), 0, TAU);
        ctx.fill();
      }
    }

    // filaments from the core to the lattice
    for (let k = 0; k < 9; k += 1) {
      const a = (k / 9) * TAU + 0.18 * Math.sin(t * 0.2 + k);
      const rEnd = R * (0.74 + 0.16 * Math.sin(k * 2.3 + t * 0.25));
      const ex = cx + Math.cos(a) * rEnd;
      const ey = cy + Math.sin(a) * rEnd * comp;
      const mx = cx + Math.cos(a + 0.5) * rEnd * 0.5;
      const my = cy + Math.sin(a + 0.5) * rEnd * 0.5;
      ctx.beginPath();
      ctx.moveTo(cx, cy);
      ctx.quadraticCurveTo(mx, my, ex, ey);
      ctx.strokeStyle = rgbaFromRgb(rgbColor, 0.17);
      ctx.lineWidth = 1;
      ctx.stroke();
      const tw = 0.5 + 0.5 * Math.sin(t * 2 + k * 1.3);
      ctx.beginPath();
      ctx.arc(ex, ey, 1.5 + tw * 1.7, 0, TAU);
      ctx.fillStyle = rgbaFromRgb(k % 3 === 0 ? rgb('#ffce8a') : rgbColor, 0.55);
      ctx.fill();
    }

    // central seed
    ctx.save();
    ctx.translate(cx, cy);
    const s = 1 + lvl * 0.2 + activation * 0.12;
    ctx.scale(s, s);
    ctx.beginPath();
    ctx.moveTo(0, -R * 0.25);
    ctx.quadraticCurveTo(R * 0.11, 0, 0, R * 0.25);
    ctx.quadraticCurveTo(-R * 0.11, 0, 0, -R * 0.25);
    ctx.closePath();
    ctx.fillStyle = 'rgba(5,18,20,0.66)';
    ctx.fill();
    ctx.strokeStyle = rgbaFromRgb(rgbColor, 0.88);
    ctx.lineWidth = 1.5;
    ctx.stroke();
    const seed = ctx.createLinearGradient(0, -R * 0.16, 0, R * 0.16);
    seed.addColorStop(0, rgbaFromRgb(rgbColor, 0));
    seed.addColorStop(0.5, 'rgba(242,255,251,0.92)');
    seed.addColorStop(1, rgbaFromRgb(rgbColor, 0));
    ctx.beginPath();
    ctx.moveTo(0, -R * 0.15);
    ctx.lineTo(0, R * 0.15);
    ctx.strokeStyle = seed;
    ctx.lineWidth = 2.6;
    ctx.stroke();
    ctx.restore();
    ctx.restore();

    const fade = ctx.createLinearGradient(0, h * 0.72, 0, h);
    fade.addColorStop(0, 'rgba(3,8,10,0)');
    fade.addColorStop(1, 'rgba(3,8,10,0.62)');
    ctx.fillStyle = fade;
    ctx.fillRect(0, h * 0.72, w, h * 0.28);
  }

  // ------------------------------------------------------------------ C
  function pushCommandHistory(t, payload) {
    if (t - commandHist.lastPush < 0.45 && commandHist.cpu.length) return;
    commandHist.lastPush = t;
    const cpu = Number.isFinite(payload?.cpuLoadPct) ? payload.cpuLoadPct : 32;
    const gpu = Number.isFinite(payload?.gpuLoadPct) ? payload.gpuLoadPct : 26;
    const ram = Number.isFinite(payload?.ramLoadPct) ? payload.ramLoadPct : 35;
    commandHist.cpu.push(cpu);
    commandHist.gpu.push(gpu);
    commandHist.ram.push(ram);
    for (const key of ['cpu', 'gpu', 'ram']) {
      if (commandHist[key].length > 40) commandHist[key].shift();
    }
  }

  function drawCommand(node, t, dt, state, audio, lowDetail, color, lvl, activation) {
    const { ctx, w, h } = node;
    if (w < 10 || h < 10) return;
    const rgbColor = color;
    const payload = getPayload();
    pushCommandHistory(t, payload);

    ctx.fillStyle = '#0b1010';
    ctx.fillRect(0, 0, w, h);

    ctx.save();
    ctx.strokeStyle = 'rgba(200,255,61,0.05)';
    ctx.lineWidth = 1;
    ctx.beginPath();
    for (let x = 11; x < w; x += 22) { ctx.moveTo(x + 0.5, 0); ctx.lineTo(x + 0.5, h); }
    for (let y = 11; y < h; y += 22) { ctx.moveTo(0, y + 0.5); ctx.lineTo(w, y + 0.5); }
    ctx.stroke();
    ctx.restore();

    // corner brackets
    ctx.save();
    ctx.strokeStyle = 'rgba(200,255,61,0.32)';
    ctx.lineWidth = 1;
    const c = 9;
    for (const [x, y, dx, dy] of [[4, 4, 1, 1], [w - 4, 4, -1, 1], [4, h - 4, 1, -1], [w - 4, h - 4, -1, -1]]) {
      ctx.beginPath();
      ctx.moveTo(x + dx * c, y);
      ctx.lineTo(x, y);
      ctx.lineTo(x, y + dy * c);
      ctx.stroke();
    }
    ctx.restore();

    const leftW = w * 0.47;
    const cx = leftW * 0.5;
    const cy = h * 0.53;
    const R = Math.min(leftW * 0.36, h * 0.38);

    ctx.save();
    ctx.translate(cx, cy);
    ctx.strokeStyle = 'rgba(200,255,61,0.16)';
    ctx.lineWidth = 1;
    for (const f of [0.4, 0.7, 1]) {
      ctx.beginPath();
      ctx.arc(0, 0, R * f, 0, TAU);
      ctx.stroke();
    }
    ctx.beginPath();
    ctx.moveTo(-R * 1.08, 0); ctx.lineTo(R * 1.08, 0);
    ctx.moveTo(0, -R * 1.08); ctx.lineTo(0, R * 1.08);
    ctx.stroke();

    // sweep: integrated, smoothly eased angle
    ctx.save();
    ctx.rotate(commandSweep);
    ctx.beginPath();
    ctx.moveTo(0, 0);
    ctx.arc(0, 0, R, -0.55, 0);
    ctx.closePath();
    const sw = ctx.createRadialGradient(0, 0, 0, 0, 0, R);
    sw.addColorStop(0, 'rgba(200,255,61,0)');
    sw.addColorStop(1, 'rgba(200,255,61,0.2)');
    ctx.fillStyle = sw;
    ctx.fill();
    ctx.restore();

    if (activation > 0.01) {
      ctx.beginPath();
      ctx.arc(0, 0, R * (0.3 + (1 - activation) * 1.2), 0, TAU);
      ctx.strokeStyle = rgbaFromRgb(rgbColor, activation * 0.7);
      ctx.lineWidth = 2 * activation + 0.4;
      ctx.stroke();
    }

    // blips
    const blipCount = lowDetail ? 3 : 5;
    for (let i = 0; i < blipCount; i += 1) {
      const a = i * 1.7 + 0.4;
      const rr = R * (0.45 + 0.13 * (i % 3));
      const blink = 0.4 + 0.6 * Math.pow(0.5 + 0.5 * Math.sin(t * 1.6 + i * 2.2), 2);
      ctx.beginPath();
      ctx.arc(Math.cos(a) * rr, Math.sin(a) * rr, 1.8 + blink * 1.4, 0, TAU);
      ctx.fillStyle = rgbaFromRgb(i === 0 ? rgbColor : rgb('#55d7e8'), 0.35 + blink * 0.6);
      ctx.fill();
    }

    // center pulse
    ctx.beginPath();
    ctx.arc(0, 0, Math.max(2, R * 0.1 * (1 + lvl * 0.55 + activation * 0.4)), 0, TAU);
    ctx.fillStyle = rgbaFromRgb(rgbColor, 0.88);
    ctx.fill();
    ctx.beginPath();
    ctx.arc(0, 0, R * (0.17 + lvl * 0.14), 0, TAU);
    ctx.strokeStyle = rgbaFromRgb(rgbColor, 0.35);
    ctx.lineWidth = 1;
    ctx.stroke();
    ctx.restore();

    // sparklines
    const gx = leftW + 10;
    const gw = w - gx - 10;
    if (gw > 56) {
      const rows = [
        { label: 'CPU %', color: '#c8ff3d', data: commandHist.cpu },
        { label: 'GPU %', color: '#55d7e8', data: commandHist.gpu },
        { label: 'RAM %', color: '#d9d2bf', data: commandHist.ram },
      ];
      const rowH = (h - 14) / 3;
      rows.forEach((row, idx) => {
        const top = 7 + idx * rowH;
        ctx.save();
        ctx.font = '9px "Cascadia Mono", Consolas, monospace';
        ctx.textBaseline = 'alphabetic';
        ctx.fillStyle = rgbaFromRgb(rgb(row.color), 0.82);
        ctx.fillText(row.label, gx, top + 9);
        ctx.fillStyle = 'rgba(255,255,255,0.06)';
        ctx.fillRect(gx, top + 14, gw, 1);
        const data = row.data;
        const n = Math.min(data.length, 28);
        if (n > 1) {
          ctx.beginPath();
          for (let i = 0; i < n; i += 1) {
            const v = clamp(data[data.length - n + i], 0, 100) / 100;
            const x = gx + (i / (n - 1)) * gw;
            const y = top + 14 + Math.max(4, rowH - 30) * (1 - v);
            if (i === 0) ctx.moveTo(x, y); else ctx.lineTo(x, y);
          }
          ctx.strokeStyle = row.color;
          ctx.lineWidth = 1.4;
          ctx.lineJoin = 'round';
          ctx.stroke();
        }
        ctx.restore();
      });
    }
  }

  const drawers = {
    industrial: (...args) => nodes['canvas-industrial'] && drawIndustrial(nodes['canvas-industrial'], ...args),
    neural: (...args) => nodes['canvas-neural'] && drawNeural(nodes['canvas-neural'], ...args),
    command: (...args) => nodes['canvas-command'] && drawCommand(nodes['canvas-command'], ...args),
  };

  function activeNodeId() {
    return `canvas-${concept}`;
  }

  function isActiveVisible() {
    if (document.hidden) return false;
    return visibility[activeNodeId()] !== false;
  }

  function setRenderMode(nextMode, nextTarget) {
    mode = nextMode;
    targetFps = nextTarget;
    document.documentElement.dataset.renderMode = nextMode;
    document.documentElement.dataset.renderProfile = renderProfile;
  }

  function clearScheduled() {
    if (raf) { cancelAnimationFrame(raf); raf = 0; }
    if (timer) { clearTimeout(timer); timer = 0; }
  }

  function computePlan(state) {
    const audio = getAudio();
    const freshEngineAudio = audio?.engineAudio === true && audio.fresh === true;
    const audioActive = !!audio && (audio.source === 'mic' || audio.source === 'demo' || freshEngineAudio);
    return latticePlan(state, {
      profile: renderProfile,
      gamingFps,
      customFps,
      hidden: document.hidden,
      visible: isActiveVisible(),
      reduceMotion,
      hasFreshAudio: audioActive,
    });
  }

  /** Smooths audio frames and motion parameters toward their targets. */
  function updateSmoothing(dt, state) {
    const raw = getAudio() || neutralAudio();
    const approx = Math.exp(-Math.max(0.0001, dt) * 14);
    const lvl = clamp(Number(raw.level) || 0, 0, 1);
    audioSmooth.level += (lvl - audioSmooth.level) * (1 - approx);
    for (const key of ['bass', 'mid', 'treble']) {
      const target = clamp(Number(raw[key]) || 0, 0, 1);
      audioSmooth[key] += (target - audioSmooth[key]) * (1 - approx);
    }
    const rawBands = Array.isArray(raw.bands) ? raw.bands : (Array.isArray(raw.bars) ? raw.bars : []);
    const fresh = raw.fresh !== false;
    for (let i = 0; i < BAND_COUNT; i += 1) {
      const target = fresh ? clamp(Number(rawBands[i]) || 0, 0, 1) : 0;
      // fast attack, softer release -> fluid equalizer-like lattice movement
      const k = target > audioSmooth.bands[i] ? 1 - Math.exp(-dt * 22) : 1 - Math.exp(-dt * 7);
      audioSmooth.bands[i] += (target - audioSmooth.bands[i]) * k;
    }
    audioSmooth.bars = audioSmooth.bands;
    audioSmooth.engineAudio = raw.engineAudio === true;
    audioSmooth.fresh = raw.fresh !== false;
    audioSmooth.source = raw.source || 'none';

    const targetEnergy = computeLatticeEnergy(state, elapsed, audioSmooth);
    energySmooth += (targetEnergy - energySmooth) * (1 - Math.exp(-dt * 8));

    const ease = (current, target, rate = 5) => current + (target - current) * (1 - Math.exp(-dt * rate));
    const rotorTarget = state === 'thinking' ? 2.3 : state === 'tool' ? 3.0 : state === 'speaking' ? 0.75
      : state === 'listening' ? 0.36 : state === 'follow_up' ? 0.18
        : state === 'approval' ? 0.035 : state === 'muted' ? 0.03
          : state === 'offline' || state === 'gaming' ? 0.06
            : state === 'error' ? 1.4 : 0.14;
    rotorSpeed = ease(rotorSpeed, rotorTarget, 4);
    rotorAngle = (rotorAngle + rotorSpeed * dt) % TAU;

    const scanTarget = state === 'thinking' ? 0.9 : state === 'tool' ? 1.1 : state === 'speaking' ? 0.45
      : state === 'listening' ? 0.32 : state === 'interrupted' ? 0.7 : state === 'muted' ? 0.05 : 0.2;
    scanSpeed = ease(scanSpeed, scanTarget, 4);
    scanAngle = (scanAngle + scanSpeed * dt) % TAU;

    const ringTarget = state === 'thinking' ? 0.9 : state === 'tool' ? 1.25 : state === 'speaking' ? 0.35
      : state === 'listening' ? 0.22 : state === 'approval' ? 0.04 : state === 'error' ? -0.6
        : state === 'muted' ? 0.02 : 0.12;
    ringSpeed = ease(ringSpeed, ringTarget, 4);
    ringAngle = (ringAngle + ringSpeed * dt) % TAU;

    const sweepTarget = state === 'thinking' ? 2.2 : state === 'speaking' ? 1.6 : state === 'listening' ? 0.9
      : state === 'muted' ? 0.25 : 1.15;
    const sweepNow = ease(commandSweepSpeed ?? 1.15, sweepTarget, 4);
    commandSweepSpeed = sweepNow;
    commandSweep = (commandSweep + sweepNow * dt) % TAU;

    for (const key of Object.keys(colorNow)) {
      const hex = (COLOR_MAPS[key][state] || COLOR_MAPS[key].idle);
      colorNow[key] = lerpRgb(colorNow[key], rgb(hex), 1 - Math.exp(-dt * 6));
    }
  }

  function recordSample(now, drawMs) {
    if (lastSampleAt > 0) {
      const delta = now - lastSampleAt;
      if (delta > 0 && delta < 2000) frameSamples.push(delta);
      if (frameSamples.length > 1800) frameSamples.shift();
    }
    lastSampleAt = now;
    if (Number.isFinite(drawMs)) {
      drawSamples.push(drawMs);
      if (drawSamples.length > 600) drawSamples.shift();
    }
  }

  function statsSummary() {
    if (!frameSamples.length) return { avgFps: 0, avgFrameMs: 0, p95FrameMs: 0, avgDrawMs: 0 };
    const sorted = frameSamples.slice().sort((a, b) => a - b);
    const sum = frameSamples.reduce((a, b) => a + b, 0);
    const p95 = sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * 0.95))] || 0;
    const drawAvg = drawSamples.length ? drawSamples.reduce((a, b) => a + b, 0) / drawSamples.length : 0;
    return {
      avgFps: Math.round((1000 / (sum / frameSamples.length)) * 10) / 10,
      avgFrameMs: Math.round((sum / frameSamples.length) * 100) / 100,
      p95FrameMs: Math.round(p95 * 100) / 100,
      avgDrawMs: Math.round(drawAvg * 100) / 100,
    };
  }

  function loop(now) {
    raf = 0;
    timer = 0;
    if (!running) return;
    if (document.hidden || !isActiveVisible()) {
      paused = true;
      setRenderMode('hidden', 0);
      return;
    }
    paused = false;
    const state = getState();
    if (state !== lastState) {
      lastState = state;
      stateChangedAt = now;
    }
    const plan = computePlan(state);
    setRenderMode(plan.mode, plan.target);
    if (plan.pause) {
      paused = true;
      return;
    }
    const interval = 1000 / plan.target;
    const tickDt = Math.max(0, now - lastLoopAt);
    lastLoopAt = now;
    let shouldDraw = false;
    if (plan.target >= 24) {
      // rAF-based limiter with fractional accumulator: exact average target
      // FPS on any display refresh (60, 82, 144, 164 Hz) without drift.
      if (frameAccum > 1000) frameAccum = 0;
      frameAccum += tickDt;
      if (frameAccum >= interval) {
        frameAccum -= interval;
        if (frameAccum > interval) frameAccum = interval;
        shouldDraw = true;
      } else {
        skippedFrames += 1;
      }
    } else if (now < nextDrawAt) {
      skippedFrames += 1;
    } else {
      shouldDraw = true;
      nextDrawAt = nextDrawAt + interval;
      if (nextDrawAt <= now) nextDrawAt = now + interval;
    }
    if (shouldDraw) {
      const dt = Math.min(0.25, Math.max(0.001, (now - lastT) / 1000));
      lastT = now;
      elapsed += dt * (reduceMotion ? 0.15 : 1);
      updateSmoothing(dt, state);
      const sinceChange = (now - stateChangedAt) / 1000;
      const activation = reduceMotion ? 0 : clamp(1 - sinceChange / FOCUS_TIMES[concept], 0, 1);
      const drawStart = performance.now();
      try {
        drawers[concept]?.(
          elapsed,
          dt,
          state,
          audioSmooth,
          plan.lowDetail,
          colorNow[concept] || rgb(IND_COLORS.idle),
          energySmooth,
          activation,
        );
      } catch (err) {
        console.error('Visualisierungsfehler:', err);
      }
      const drawMs = performance.now() - drawStart;
      drawnFrames += 1;
      frames += 1;
      recordSample(now, drawMs);
      try {
        onTick?.(now);
      } catch (err) {
        console.error('Tick-Fehler:', err);
      }
    }
    if (now - fpsWindow >= 1000) {
      fps = Math.round((frames * 1000) / (now - fpsWindow));
      frames = 0;
      fpsWindow = now;
    }
    if (plan.target >= 24) {
      raf = requestAnimationFrame(loop);
    } else {
      const delay = Math.max(4, nextDrawAt - performance.now());
      timer = setTimeout(() => loop(performance.now()), delay);
    }
  }

  function wake() {
    if (!running) return;
    if (document.hidden || !isActiveVisible()) return;
    const state = getState();
    const plan = computePlan(state);
    setRenderMode(plan.mode, plan.target);
    if (plan.pause) {
      paused = true;
      clearScheduled();
      return;
    }
    paused = false;
    // The loop is already scheduled: let the next tick apply the new plan.
    // Drawing here as well would add extra frames on every audio event.
    if (raf || timer) return;
    const now = performance.now();
    if (now - lastT > 250) lastT = now - 16;
    lastLoopAt = now;
    frameAccum = 1000 / Math.max(1, plan.target);
    nextDrawAt = Math.min(nextDrawAt, now);
    loop(now);
  }

  return {
    start() {
      if (running) return;
      running = true;
      lastT = performance.now();
      lastLoopAt = lastT;
      fpsWindow = lastT;
      nextDrawAt = lastT;
      frameAccum = 0;
      if (document.hidden) {
        paused = true;
        setRenderMode('hidden', 0);
        return;
      }
      const plan = computePlan(getState());
      setRenderMode(plan.mode, plan.target);
      if (plan.pause) {
        paused = true;
        return;
      }
      wake();
    },
    setConcept(next) {
      concept = next;
      requestAnimationFrame(() => {
        resizeOne('canvas-industrial');
        resizeOne('canvas-neural');
        resizeOne('canvas-command');
        wake();
        setTimeout(wake, 80);
      });
    },
    resizeActive() {
      resizeOne('canvas-industrial');
      resizeOne('canvas-neural');
      resizeOne('canvas-command');
      wake();
    },
    wake,
    /** Switches render profile live. Accepts optional gamingFps/customFps. */
    setRenderProfile(profile, options = {}) {
      renderProfile = normalizeRenderProfile(profile);
      if (options.gamingFps !== undefined && Number.isFinite(Number(options.gamingFps))) {
        gamingFps = Math.max(0, Math.min(30, Number(options.gamingFps)));
      }
      if (options.customFps !== undefined && Number.isFinite(Number(options.customFps))) {
        customFps = Math.max(5, Math.min(144, Number(options.customFps)));
      }
      document.documentElement.dataset.renderProfile = renderProfile;
      wake();
      return this.getRenderProfile();
    },
    getRenderProfile() {
      return { profile: renderProfile, gamingFps, customFps };
    },
    getFps() {
      return fps;
    },
    getStats() {
      const audio = getAudio();
      const summary = statsSummary();
      return {
        mode,
        targetFps,
        fps,
        avgFps: summary.avgFps,
        avgFrameMs: summary.avgFrameMs,
        p95FrameMs: summary.p95FrameMs,
        avgDrawMs: summary.avgDrawMs,
        drawnFrames,
        skippedFrames,
        profile: renderProfile,
        gamingFps,
        customFps,
        paused,
        gaming: renderProfile === 'gaming',
        reducedMotion: reduceMotion,
        hidden: document.hidden,
        visibilityState: document.visibilityState,
        hasFocus: document.hasFocus?.() === true,
        activeConcept: concept,
        visible: !document.hidden && isActiveVisible(),
        latticeState: lastState,
        engineAudio: audio?.engineAudio === true,
        audioFresh: audio?.fresh === true,
        audioSource: audio?.source || 'none',
      };
    },
    stop() {
      running = false;
      clearScheduled();
    },
  };
}
