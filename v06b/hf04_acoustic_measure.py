"""V06B-HF04 acoustic latency chain T0-T6 evaluator (offline + live-ready).

The module never records audio itself and never stores raw captures. It
evaluates already prepared, short-lived WAV loopback captures and the opt-in
engine diagnostics JSONL (events T1-T5). Missing measurement points are
reported as INCONCLUSIVE; no internal replacement value is substituted.

Time base:
  T0 = first stimulus speech sample found in the input loopback WAV by
       normalized cross-correlation with the known stimulus WAV
  T1 = first `barge_vad_onset` diag event
  T2 = first `echo_guard_decision` diag event with allowed=true
  T3 = `barge_in` diag event (accepted barge-in)
  T4 = `cancel` diag event (brain/TTS abort)
  T5 = `queue_cleared` diag event (engine + echo render queue cleared)
  T6 = first time after T3 where the output loopback WAV stays below
       -50 dBFS for at least 100 ms (10 ms frame hop, 10 ms clip guard)

All values are UTC epoch milliseconds. P95 uses the nearest-rank method.
"""
from __future__ import annotations

import argparse
import json
import math
import sys
import wave
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any, Iterable

try:
    import numpy as np
except Exception:  # pragma: no cover - numpy is present in the project venv
    np = None  # type: ignore

SILENCE_DBFS = -50.0
SILENCE_HOLD_MS = 100.0
SILENCE_FRAME_MS = 10.0
CLIP_GUARD_MS = 10.0
TARGET_MS = 350.0


@dataclass
class TrialResult:
    trial_id: str
    category: str = ""
    status: str = "INCONCLUSIVE"
    t0_ms: float | None = None
    t1_ms: float | None = None
    t2_ms: float | None = None
    t3_ms: float | None = None
    t4_ms: float | None = None
    t5_ms: float | None = None
    t6_ms: float | None = None
    latency_ms: float | None = None
    interruption_failed: bool = False
    reasons: list[str] | None = None
    uncertainty_ms: float = 0.0

    def __post_init__(self) -> None:
        if self.reasons is None:
            self.reasons = []


def _require_numpy() -> None:
    if np is None:  # pragma: no cover
        raise RuntimeError("numpy is required for HF04 acoustic measurement")


def read_wav_mono(path: str | Path) -> tuple[int, "np.ndarray"]:
    """Read a PCM16 mono WAV (or first channel of PCM16) as float32 [-1, 1]."""
    _require_numpy()
    with wave.open(str(path), "rb") as w:
        if w.getsampwidth() != 2:
            raise ValueError(f"unsupported sample width {w.getsampwidth()} in {path}")
        sr = w.getframerate()
        channels = w.getnchannels()
        raw = w.readframes(w.getnframes())
    data = np.frombuffer(raw, dtype="<i2").astype(np.float32) / 32768.0
    if channels > 1:
        data = data.reshape(-1, channels)[:, 0]
    return int(sr), data


def write_wav_mono(path: str | Path, sr: int, samples: "np.ndarray") -> None:
    """Write float samples as PCM16 mono WAV (used by offline tests/harness)."""
    _require_numpy()
    arr = np.clip(np.asarray(samples, dtype=np.float32), -1.0, 1.0)
    pcm = (arr * 32767.0).astype("<i2")
    with wave.open(str(path), "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(int(sr))
        w.writeframes(pcm.tobytes())


def _first_active_sample(samples: "np.ndarray", threshold: float = 0.01) -> int:
    peak = float(np.max(np.abs(samples))) if samples.size else 0.0
    if peak <= 1e-6:
        return 0
    limit = max(threshold * peak, 1e-4)
    idx = np.argmax(np.abs(samples) > limit)
    return int(idx)


def estimate_t0_ms(
    stimulus_wav: str | Path,
    input_loopback_wav: str | Path,
    input_start_epoch_ms: float,
    min_correlation: float = 0.25,
) -> tuple[float | None, dict[str, Any]]:
    """Find the stimulus speech onset in the input loopback by correlation.

    Returns (t0_epoch_ms, details). t0 is None when correlation is too weak
    or the sample rates differ (INCONCLUSIVE, no guessed timestamp).
    """
    _require_numpy()
    sr_s, stim = read_wav_mono(stimulus_wav)
    sr_in, inp = read_wav_mono(input_loopback_wav)
    details: dict[str, Any] = {"stimulus_sr": sr_s, "input_sr": sr_in}
    if sr_s != sr_in:
        details["error"] = "sample_rate_mismatch"
        return None, details
    if stim.size == 0 or inp.size == 0 or stim.size > inp.size:
        details["error"] = "empty_or_short_capture"
        return None, details
    onset = _first_active_sample(stim)
    s = stim - float(np.mean(stim))
    x = inp - float(np.mean(inp))
    e_s = float(np.sum(s * s))
    if e_s <= 1e-12:
        details["error"] = "silent_stimulus"
        return None, details
    n = 1
    while n < inp.size + stim.size:
        n <<= 1
    corr = np.fft.irfft(
        np.fft.rfft(x, n) * np.conj(np.fft.rfft(s, n)), n
    )[: inp.size - stim.size + 1]
    # Normalize by local input energy for a correlation coefficient.
    cs = np.concatenate([[0.0], np.cumsum(x.astype(np.float64) ** 2)])
    energy = cs[stim.size :] - cs[: inp.size - stim.size + 1]
    denom = np.sqrt(np.maximum(energy, 1e-12) * e_s)
    norm = np.clip(corr / denom, -1.0, 1.0)
    # Ignore lags where the capture is (nearly) silent: otherwise normalization
    # amplifies tiny FFT residual energy into a false peak.
    norm[energy < 1e-3 * e_s] = -1.0
    lag = int(np.argmax(norm))
    peak = float(norm[lag])
    details["correlation"] = round(peak, 4)
    details["lag_ms"] = round(lag * 1000.0 / sr_in, 3)
    if not math.isfinite(peak) or peak < min_correlation:
        details["error"] = "low_correlation"
        return None, details
    onset_in_capture = lag + onset
    details["stimulus_onset_ms"] = round(onset_in_capture * 1000.0 / sr_in, 3)
    t0 = float(input_start_epoch_ms) + onset_in_capture * 1000.0 / sr_in
    return t0, details


def load_diag_events(path: str | Path) -> list[dict[str, Any]]:
    """Load opt-in live diagnostics JSONL events (only rows with type=event)."""
    events: list[dict[str, Any]] = []
    p = Path(path)
    if not p.is_file():
        return events
    for line in p.read_text(encoding="utf-8", errors="replace").splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            row = json.loads(line)
        except Exception:
            continue
        if not isinstance(row, dict):
            continue
        # Accept diag JSONL rows as well as plain event dumps used in tests.
        if row.get("type") not in (None, "event"):
            continue
        name = row.get("event") or row.get("name")
        t = row.get("t", row.get("ts_ms"))
        if not name or t is None:
            continue
        try:
            t_ms = float(t)
        except Exception:
            continue
        events.append({
            "event": str(name),
            "t_ms": t_ms,
            "data": row.get("data") if isinstance(row.get("data"), dict) else row,
        })
    events.sort(key=lambda e: e["t_ms"])
    return events


def _first_event_time(events: Iterable[dict[str, Any]], name: str) -> float | None:
    for ev in events:
        if ev["event"] == name:
            return float(ev["t_ms"])
    return None


def _first_guard_allow(events: Iterable[dict[str, Any]]) -> float | None:
    for ev in events:
        if ev["event"] != "echo_guard_decision":
            continue
        data = ev.get("data") or {}
        allowed = data.get("allowed")
        decision = str(data.get("decision") or "")
        if allowed is True or (allowed is None and decision.startswith("allow")):
            return float(ev["t_ms"])
    return None


def frame_rms_dbfs(
    samples: "np.ndarray", sr: int, frame_ms: float = SILENCE_FRAME_MS
) -> tuple[list[float], float]:
    hop = max(1, int(round(sr * frame_ms / 1000.0)))
    vals: list[float] = []
    for start in range(0, len(samples) - hop + 1, hop):
        seg = samples[start : start + hop].astype(np.float64)
        rms = float(np.sqrt(np.mean(seg * seg)))
        vals.append(20.0 * math.log10(max(rms, 1e-6)))
    return vals, frame_ms


def find_audible_end_in_samples(
    samples: "np.ndarray",
    sr: int,
    after_epoch_ms: float,
    output_start_epoch_ms: float,
    threshold_dbfs: float = SILENCE_DBFS,
    hold_ms: float = SILENCE_HOLD_MS,
    guard_ms: float = CLIP_GUARD_MS,
    frame_ms: float = SILENCE_FRAME_MS,
) -> tuple[float | None, dict[str, Any]]:
    _require_numpy()
    details: dict[str, Any] = {
        "threshold_dbfs": threshold_dbfs,
        "hold_ms": hold_ms,
        "guard_ms": guard_ms,
    }
    if sr <= 0 or samples.size == 0:
        details["error"] = "empty_output_capture"
        return None, details
    start_ms_for_scan = (after_epoch_ms - output_start_epoch_ms) + guard_ms
    hop = max(1, int(round(sr * frame_ms / 1000.0)))
    first = int(round(start_ms_for_scan * sr / 1000.0))
    if first < 0:
        first = 0
    need_frames = int(math.ceil(hold_ms / frame_ms))
    db: list[float] = []
    idxs: list[int] = []
    start = first
    while start + hop <= len(samples):
        seg = samples[start : start + hop].astype(np.float64)
        rms = float(np.sqrt(np.mean(seg * seg)))
        db.append(20.0 * math.log10(max(rms, 1e-6)))
        idxs.append(start)
        start += hop
    run = 0
    for i, value in enumerate(db):
        if value < threshold_dbfs:
            run += 1
            if run >= need_frames:
                silence_start = idxs[i - need_frames + 1]
                t6 = float(output_start_epoch_ms) + silence_start * 1000.0 / sr
                details["silence_start_ms_rel"] = round(silence_start * 1000.0 / sr, 3)
                return t6, details
        else:
            run = 0
    details["error"] = "no_100ms_silence_after_t3"
    return None, details


def _trial_events(trial: dict[str, Any], events: list[dict[str, Any]]) -> tuple[list[dict[str, Any]], list[str]]:
    """Attribute diag events to one trial with an explicit window or turn id.

    A shared live diag JSONL contains many turns. Without an explicit
    events_start_epoch_ms/events_end_epoch_ms window or turn_id, events cannot
    be attributed safely; the trial is then INCONCLUSIVE instead of reusing
    another trial's timestamps.
    """
    reasons: list[str] = []
    turn_id = trial.get("turn_id")
    start = trial.get("events_start_epoch_ms")
    end = trial.get("events_end_epoch_ms")
    filtered = events
    if start is None or end is None:
        if not turn_id:
            reasons.append(
                "event attribution missing: need events_start_epoch_ms/events_end_epoch_ms or turn_id"
            )
            filtered = []
    else:
        try:
            start_ms = float(start)
            end_ms = float(end)
        except Exception:
            reasons.append("event attribution window invalid")
            filtered = []
        else:
            if start_ms > end_ms:
                reasons.append("event attribution window invalid: start > end")
                filtered = []
            else:
                filtered = [
                    ev for ev in filtered if start_ms <= float(ev["t_ms"]) <= end_ms
                ]
    if turn_id:
        tid = str(turn_id)
        filtered = [
            ev
            for ev in filtered
            if str((ev.get("data") or {}).get("turnId") or "") == tid
        ]
    return filtered, reasons


def _ordering_reasons(res: TrialResult) -> list[str]:
    points = [
        ("T0", res.t0_ms),
        ("T1", res.t1_ms),
        ("T2", res.t2_ms),
        ("T3", res.t3_ms),
        ("T4", res.t4_ms),
        ("T5", res.t5_ms),
        ("T6", res.t6_ms),
    ]
    reasons: list[str] = []
    for (prev_name, prev), (next_name, nxt) in zip(points, points[1:]):
        if prev is not None and nxt is not None and nxt + 1e-6 < prev:
            reasons.append(f"order violation: {next_name} < {prev_name}")
    return reasons


def evaluate_trial(trial: dict[str, Any], target_ms: float = TARGET_MS) -> TrialResult:
    """Evaluate one trial from loopback WAVs, stimulus WAV and diag JSONL."""
    trial_id = str(trial.get("id") or trial.get("trial_id") or "trial")
    category = str(trial.get("category") or "")
    res = TrialResult(trial_id=trial_id, category=category)
    res.uncertainty_ms = float(trial.get("uncertainty_ms") or 0.0)
    raw_events = load_diag_events(trial["events_jsonl"]) if trial.get("events_jsonl") else []
    events, attr_reasons = _trial_events(trial, raw_events)
    res.reasons.extend(attr_reasons)
    if attr_reasons:
        res.status = "INCONCLUSIVE"
        return res
    res.t1_ms = _first_event_time(events, "barge_vad_onset")
    res.t2_ms = _first_guard_allow(events)
    res.t3_ms = _first_event_time(events, "barge_in")
    res.t4_ms = _first_event_time(events, "cancel")
    res.t5_ms = _first_event_time(events, "queue_cleared")

    if trial.get("stimulus_wav") and trial.get("input_loopback_wav") and trial.get("input_start_epoch_ms") is not None:
        try:
            res.t0_ms, _ = estimate_t0_ms(
                trial["stimulus_wav"],
                trial["input_loopback_wav"],
                float(trial["input_start_epoch_ms"]),
            )
        except Exception as exc:
            res.reasons.append(f"T0 error: {exc}")
    else:
        res.reasons.append("T0 inputs missing")

    if res.t3_ms is not None and trial.get("output_loopback_wav") and trial.get("output_start_epoch_ms") is not None:
        try:
            sr_o, out = read_wav_mono(trial["output_loopback_wav"])
            out_start = float(trial["output_start_epoch_ms"])
            out_end = out_start + len(out) * 1000.0 / sr_o
            if not (out_start <= res.t3_ms <= out_end):
                res.reasons.append("T3 outside output loopback capture")
            else:
                res.t6_ms, _ = find_audible_end_in_samples(
                    out,
                    sr_o,
                    res.t3_ms,
                    out_start,
                    threshold_dbfs=float(trial.get("silence_dbfs", SILENCE_DBFS)),
                    hold_ms=float(trial.get("silence_hold_ms", SILENCE_HOLD_MS)),
                    guard_ms=float(trial.get("clip_guard_ms", CLIP_GUARD_MS)),
                )
        except Exception as exc:
            res.reasons.append(f"T6 error: {exc}")
    elif res.t3_ms is None:
        res.reasons.append("T3 missing (no barge-in accepted)")
    else:
        res.reasons.append("T6 inputs missing")

    # T3 absent after T0: failed interruption, not a substituted latency.
    if res.t0_ms is not None and res.t3_ms is None:
        res.interruption_failed = True
        res.status = "FAILED_INTERRUPTION"
        res.reasons.append("interruption not accepted")
        return res

    missing = [
        name
        for name, value in (
            ("T0", res.t0_ms),
            ("T1", res.t1_ms),
            ("T2", res.t2_ms),
            ("T3", res.t3_ms),
            ("T4", res.t4_ms),
            ("T5", res.t5_ms),
            ("T6", res.t6_ms),
        )
        if value is None
    ]
    res.reasons.extend(_ordering_reasons(res))
    if missing:
        res.reasons.append("missing: " + ",".join(missing))
    if missing or res.reasons:
        res.status = "INCONCLUSIVE"
        return res
    res.latency_ms = float(res.t6_ms) - float(res.t0_ms)
    if res.latency_ms <= target_ms:
        res.status = "PASS"
    else:
        res.status = "FAIL"
        res.reasons.append(f"latency {res.latency_ms:.1f} ms > {target_ms:.0f} ms")
    return res


def nearest_rank_percentile(values: Iterable[float], percentile: float) -> float | None:
    ordered = sorted(float(v) for v in values)
    n = len(ordered)
    if n == 0:
        return None
    rank = max(1, int(math.ceil(percentile / 100.0 * n)))
    return ordered[min(rank, n) - 1]


def summarize_trials(
    results: Iterable[TrialResult | dict[str, Any]],
    target_ms: float = TARGET_MS,
    uncertainty_ms: float = 0.0,
) -> dict[str, Any]:
    rows: list[TrialResult] = [
        r if isinstance(r, TrialResult) else TrialResult(**r) for r in results
    ]
    counts = {"PASS": 0, "FAIL": 0, "INCONCLUSIVE": 0, "FAILED_INTERRUPTION": 0}
    for r in rows:
        counts[r.status] = counts.get(r.status, 0) + 1
    latencies = [r.latency_ms for r in rows if r.latency_ms is not None]
    measured = len(latencies)
    p50 = nearest_rank_percentile(latencies, 50.0)
    p95 = nearest_rank_percentile(latencies, 95.0)
    too_high = [r.trial_id for r in rows if r.latency_ms is not None and r.latency_ms > target_ms]
    failed = [r.trial_id for r in rows if r.status == "FAILED_INTERRUPTION"]
    inconclusive = [r.trial_id for r in rows if r.status == "INCONCLUSIVE"]
    out = {
        "target_ms": target_ms,
        "total_trials": len(rows),
        "measured_trials": measured,
        "counts": counts,
        "p50_ms": round(p50, 3) if p50 is not None else None,
        "p95_ms": round(p95, 3) if p95 is not None else None,
        "min_ms": round(min(latencies), 3) if latencies else None,
        "max_ms": round(max(latencies), 3) if latencies else None,
        "uncertainty_ms": round(float(uncertainty_ms), 3),
        "p95_with_uncertainty_ms": (
            round(p95 + float(uncertainty_ms), 3)
            if p95 is not None and uncertainty_ms
            else (round(p95, 3) if p95 is not None else None)
        ),
        "p95_within_target": bool(p95 is not None and p95 <= target_ms),
        "latency_over_target": too_high,
        "failed_interruptions": failed,
        "inconclusive_trials": inconclusive,
        "note": "P95 nearest-rank over measured T0-T6 pairs; missing points are never replaced.",
    }
    if counts.get("INCONCLUSIVE", 0) or counts.get("FAILED_INTERRUPTION", 0):
        out["acceptance"] = "INCONCLUSIVE_OR_FAILED"
    elif counts.get("FAIL", 0):
        out["acceptance"] = "FAIL_LATENCY"
    else:
        out["acceptance"] = "PASS"
    return out


def evaluate_manifest(manifest: dict[str, Any]) -> dict[str, Any]:
    target = float(manifest.get("target_ms", TARGET_MS))
    uncertainty = float(manifest.get("uncertainty_ms", 0.0))
    trials = manifest.get("trials") or []
    results: list[TrialResult] = []
    for i, trial in enumerate(trials):
        t = dict(trial)
        t.setdefault("id", f"trial-{i + 1}")
        t.setdefault("uncertainty_ms", uncertainty)
        results.append(evaluate_trial(t, target))
    summary = summarize_trials(results, target_ms=target, uncertainty_ms=uncertainty)
    return {"summary": summary, "trials": [asdict(r) for r in results]}


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="HF04 T0-T6 acoustic loopback evaluator")
    ap.add_argument("manifest", help="JSON manifest with trial WAV/JSONL paths")
    ap.add_argument("--out", help="optional JSON result path")
    ap.add_argument("--target-ms", type=float, default=None)
    ap.add_argument("--uncertainty-ms", type=float, default=None)
    args = ap.parse_args(argv)
    manifest = json.loads(Path(args.manifest).read_text(encoding="utf-8"))
    if args.target_ms is not None:
        manifest["target_ms"] = args.target_ms
    if args.uncertainty_ms is not None:
        manifest["uncertainty_ms"] = args.uncertainty_ms
    result = evaluate_manifest(manifest)
    text = json.dumps(result, ensure_ascii=False, indent=2)
    if args.out:
        Path(args.out).write_text(text + "\n", encoding="utf-8")
    print(text)
    acceptance = result["summary"]["acceptance"]
    return 0 if acceptance == "PASS" else 2


if __name__ == "__main__":
    raise SystemExit(main())
