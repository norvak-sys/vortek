// FERRUM U01 prototype · audio input / synthetic demo signal
// No audio leaves this page through this module. Browser speech recognition (app.js) is separate.

const BAR_COUNT = 24;

export function createAudioEngine() {
  let mode = 'idle'; // idle | mic | demo
  let analyser = null;
  let audioCtx = null;
  let stream = null;
  let timeData = null;
  let freqData = null;
  let demoUntil = 0;
  let demoTimeout = null;
  let smoothLevel = 0;
  const bars = new Array(BAR_COUNT).fill(0.06);

  const now = () => performance.now();

  function rebuildBarsFromFreq() {
    if (!analyser || !freqData) return 0;
    analyser.getByteFrequencyData(freqData);
    let bassSum = 0;
    let level = 0;
    for (let i = 0; i < BAR_COUNT; i += 1) {
      // logarithmic-ish grouping so low frequencies do not take all bars
      const start = Math.floor(Math.pow(i / BAR_COUNT, 1.6) * freqData.length * 0.7);
      const end = Math.max(start + 1, Math.floor(Math.pow((i + 1) / BAR_COUNT, 1.6) * freqData.length * 0.7));
      let sum = 0;
      for (let j = start; j < end && j < freqData.length; j += 1) sum += freqData[j];
      const v = sum / Math.max(1, end - start) / 255;
      bars[i] = Math.pow(v, 0.8);
      level += bars[i];
      if (i < 2) bassSum += v;
    }
    return { level: level / BAR_COUNT, bass: bassSum / 2 };
  }

  function synthetic(t) {
    // Deterministic layered envelope; pretends to be speech-like for visual testing only.
    const beat = Math.pow(Math.max(0, Math.sin(t * 0.0045)), 4);
    const phrase = 0.55 + 0.25 * Math.sin(t * 0.0021 + 0.4) + 0.2 * Math.sin(t * 0.0067);
    const level = Math.min(1, Math.max(0.08, phrase * 0.62 + beat * 0.28));
    for (let i = 0; i < BAR_COUNT; i += 1) {
      const x = i / (BAR_COUNT - 1);
      const wobble = 0.5 + 0.5 * Math.sin(t * (0.005 + x * 0.004) + i * 0.9);
      const shape = Math.sin(Math.PI * (0.12 + x * 0.82));
      bars[i] = Math.min(1, 0.08 + level * shape * (0.55 + 0.45 * wobble));
    }
    return { level, bass: level * 0.85 };
  }

  function stopDemoTimeout() {
    if (demoTimeout) clearTimeout(demoTimeout);
    demoTimeout = null;
  }

  return {
    get mode() {
      return mode === 'demo' && now() > demoUntil ? 'idle' : mode;
    },

    label() {
      const m = this.mode;
      if (m === 'mic') return 'Mikrofon (Analyser)';
      if (m === 'demo') return 'Demo-Signal';
      return 'synthetisch';
    },

    async startMic() {
      if (!navigator.mediaDevices?.getUserMedia) throw new Error('getUserMedia nicht verfügbar');
      const AC = window.AudioContext || window.webkitAudioContext;
      if (!AC) throw new Error('WebAudio nicht verfügbar');
      this.stopMic();
      stream = await navigator.mediaDevices.getUserMedia({
        audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true },
      });
      audioCtx = new AC();
      if (audioCtx.state === 'suspended') await audioCtx.resume().catch(() => {});
      const source = audioCtx.createMediaStreamSource(stream);
      analyser = audioCtx.createAnalyser();
      analyser.fftSize = 1024;
      analyser.smoothingTimeConstant = 0.78;
      source.connect(analyser);
      timeData = new Float32Array(analyser.fftSize);
      freqData = new Uint8Array(analyser.frequencyBinCount);
      stopDemoTimeout();
      demoUntil = 0;
      mode = 'mic';
      return true;
    },

    stopMic() {
      if (mode === 'mic') mode = 'idle';
      try { analyser?.disconnect(); } catch { /* ignore */ }
      analyser = null;
      if (stream) {
        for (const track of stream.getTracks()) {
          try { track.stop(); } catch { /* ignore */ }
        }
      }
      stream = null;
      if (audioCtx) {
        audioCtx.close().catch(() => {});
      }
      audioCtx = null;
      timeData = null;
      freqData = null;
    },

    startDemo(ms = 5000) {
      if (mode === 'mic') return false;
      stopDemoTimeout();
      mode = 'demo';
      demoUntil = now() + ms;
      demoTimeout = setTimeout(() => {
        if (mode === 'demo' && now() >= demoUntil) mode = 'idle';
        demoTimeout = null;
      }, ms);
      return true;
    },

    /** Called every animation frame. Returns smoothed level, bass and bar heights (0..1). */
    sample() {
      const t = now();
      let level = 0.045 + 0.02 * Math.sin(t / 650);
      let bass = level * 0.6;

      if (mode === 'mic' && analyser && timeData && freqData) {
        analyser.getFloatTimeDomainData(timeData);
        let sum = 0;
        for (let i = 0; i < timeData.length; i += 1) sum += timeData[i] * timeData[i];
        const rmsLevel = Math.sqrt(sum / timeData.length);
        const fb = rebuildBarsFromFreq();
        level = Math.min(1, rmsLevel * 3.6 + fb.level * 0.35);
        bass = fb.bass;
      } else if (mode === 'demo' && t < demoUntil) {
        const syn = synthetic(t);
        level = syn.level;
        bass = syn.bass;
      } else {
        if (mode === 'demo') mode = 'idle';
        for (let i = 0; i < BAR_COUNT; i += 1) {
          bars[i] = Math.max(0.06, 0.07 + 0.04 * Math.sin(t / 620 + i * 0.45));
        }
      }

      smoothLevel += (level - smoothLevel) * 0.22;
      return {
        level: smoothLevel,
        bass,
        bars: mode === 'idle' ? bars : bars.slice(),
        source: this.mode,
      };
    },
  };
}
