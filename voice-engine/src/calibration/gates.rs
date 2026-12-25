//! V06C-EARLY: quality gates with concrete German feedback.

use super::meter::{round1, NoiseSummary, SpeechSummary, TempoSummary, NOISE_SILENCE_RATIO_MAX};
use super::contract::GateResult;
use serde::{Deserialize, Serialize};

pub const SNR_MIN_DB: f32 = 15.0;
pub const CLIPPING_MAX_RATIO: f32 = 0.01;
/// Stable noise-floor ceiling (unchanged value; experimental calibration
/// parameter, validated by automated tests before any tuning).
/// Experimental target for Suitable (statistical).
pub const NOISE_STABILITY_MAX_DB: f32 = 6.0;
/// Experimental second statistical warning threshold. Exceeding it alone is
/// still Limited (technical usable signal with statistical anomalies), never
/// automatically Unsuitable.
pub const NOISE_STABILITY_WARN_MAX_DB: f32 = 9.0;
/// Experimental Suitable target share of outlier frames (> median + 12 dB).
pub const NOISE_OUTLIER_RATIO_MAX: f32 = 0.05;
/// Experimental second statistical warning threshold for outliers (still Limited).
pub const NOISE_OUTLIER_WARN_MAX_RATIO: f32 = 0.10;
/// Experimental Suitable target share of relative level dips (> 15 dB below
/// the active median). Statistical level anomaly, not a technical interruption.
pub const NOISE_RELATIVE_DIP_RATIO_MAX: f32 = 0.02;
/// Experimental second statistical warning threshold for relative level dips.
pub const NOISE_RELATIVE_DIP_WARN_MAX_RATIO: f32 = 0.10;
/// Experimental max share of speech-like frames during the quiet noise step.
/// Speech contamination always means retry (Unsuitable), never a warning.
pub const NOISE_SPEECH_RATIO_MAX: f32 = 0.10;
/// Experimental technical interruption limits: ONLY missing frames, exact
/// digital zeros and near-silent frames (< -120 dBFS). Relative level dips are
/// statistical and never count as technical interruptions.
pub const NOISE_INTERRUPTION_RATIO_MAX: f32 = 0.02;
pub const NOISE_INTERRUPTION_LONGEST_MAX_MS: u32 = 150;
pub const SPEECH_RATIO_MIN: f32 = 0.5;
pub const TEMPO_MIN: f32 = 2.5;
pub const TEMPO_MAX: f32 = 7.0;
pub const PAUSE_MIN_COUNT: u32 = 1;
pub const ECHO_SUPPRESSION_MIN_DB: f32 = 6.0;
pub const ECHO_PROBE_MIN_MS: u32 = 300;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Feedback {
    pub gate: String,
    pub passed: bool,
    pub message: String,
}

/// Classification of the quiet noise-floor measurement (experimental limits).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoiseClass {
    /// Suitable (wire id "stable"): hard criteria pass and all statistical
    /// targets are met (stability <= 6 dB, outliers <= 5 %, relative dips <= 2 %).
    Stable,
    /// Limited (wire id "limited"): technical usable signal, no hard failure,
    /// but at least one statistical criterion exceeds its Suitable target.
    /// Explicit warning continue is offered after the 3 s -> 6 s extension.
    Limited,
    /// Unsuitable (wire id "unsuitable"): proven relevant technical failure
    /// (missing frames, audio errors, exact zeros, high silence share, invalid
    /// active reference, clipping), speech contamination (retry) or no
    /// sufficiently reliable measurement basis.
    Unsuitable,
}

impl NoiseClass {
    pub fn id(&self) -> &'static str {
        match self {
            NoiseClass::Stable => "stable",
            NoiseClass::Limited => "limited",
            NoiseClass::Unsuitable => "unsuitable",
        }
    }
}

/// Experimental classification used for the adaptive 3 s -> 6 s extension and
/// for the warning-vs-block decision.
/// Hard technical exclusion criteria. Any hit always blocks and can never be
/// bypassed by the warning path.
pub fn hard_technical_failure(summary: &NoiseSummary) -> bool {
    summary.missing_frames > 0
        || summary.audio_errors > 0
        || summary.zero_frames > 0
        || summary.silent_ratio > NOISE_SILENCE_RATIO_MAX
        || !summary.active_reference_valid
        || summary.clipping_ratio > CLIPPING_MAX_RATIO
        || summary.interruption_ratio > NOISE_INTERRUPTION_RATIO_MAX
        || summary.longest_interruption_ms > NOISE_INTERRUPTION_LONGEST_MAX_MS
}

/// Speech contamination during the noise step requires a new measurement.
pub fn speech_contaminated(summary: &NoiseSummary) -> bool {
    summary.speech_ratio > NOISE_SPEECH_RATIO_MAX
}

/// Statistical criteria use Suitable target thresholds; exceeding them (even
/// above the second warning threshold) makes the measurement Limited, never
/// Unsuitable by itself.
pub fn statistical_anomaly(summary: &NoiseSummary) -> bool {
    summary.stability_db > NOISE_STABILITY_MAX_DB
        || summary.outlier_ratio > NOISE_OUTLIER_RATIO_MAX
        || summary.quiet_ratio > NOISE_RELATIVE_DIP_RATIO_MAX
}

pub fn classify_noise(summary: &NoiseSummary) -> NoiseClass {
    if hard_technical_failure(summary) || speech_contaminated(summary) {
        NoiseClass::Unsuitable
    } else if statistical_anomaly(summary) {
        NoiseClass::Limited
    } else {
        NoiseClass::Stable
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StepEvaluation {
    pub passed: bool,
    pub gates: Vec<GateResult>,
    pub feedback: Vec<Feedback>,
}

impl StepEvaluation {
    fn from(gates: Vec<GateResult>) -> Self {
        let feedback = gates.iter().map(feedback_for).collect();
        let passed = !gates.is_empty() && gates.iter().all(|g| g.passed);
        Self { passed, gates, feedback }
    }
}

fn feedback_for(gate: &GateResult) -> Feedback {
    let v = gate.value;
    let message = match gate.id.as_str() {
        "snr_min" => {
            if gate.passed {
                format!("Pegel gut (SNR {v:.1} dB).")
            } else {
                format!("Zu leise oder zu nah am Grundrauschen (SNR {v:.1} dB, mindestens {SNR_MIN_DB:.0} dB). Bitte näher ans Mikrofon sprechen.")
            }
        }
        "clipping_max" => {
            if gate.passed {
                "Kein Übersteuern erkannt.".to_string()
            } else {
                format!("Übersteuerung erkannt ({:.2} % der Abtastwerte, höchstens {:.0} %). Bitte Eingangspegel senken (leiser sprechen oder Mikrofonverstärkung reduzieren).", v * 100.0, CLIPPING_MAX_RATIO * 100.0)
            }
        }
        "noise_stability_max" => {
            if gate.passed {
                format!("Grundrauschen stabil (Schwankung {v:.1} dB, p90−p10, Ziel ≤ {NOISE_STABILITY_MAX_DB:.0} dB).")
            } else if v <= NOISE_STABILITY_WARN_MAX_DB {
                format!("Grundrauschen statistisch grenzwertig (Schwankung {v:.1} dB; Ziel {NOISE_STABILITY_MAX_DB:.0} dB, weitere Warnschwelle {NOISE_STABILITY_WARN_MAX_DB:.0} dB, experimentell). Technisch brauchbares Signal: du kannst mit Hinweis fortfahren oder erneut messen.")
            } else {
                format!("Grundrauschen statistisch zu unruhig (Schwankung {v:.1} dB; Ziel {NOISE_STABILITY_MAX_DB:.0} dB, weitere Warnschwelle {NOISE_STABILITY_WARN_MAX_DB:.0} dB überschritten, experimentell). Kein technischer Fehler; technisch brauchbares Signal: du kannst mit Hinweis fortfahren oder erneut messen.")
            }
        }
        "noise_outliers_max" => {
            if gate.passed {
                format!("Ausreißeranteil unauffällig (Anteil {:.2}, Ziel ≤ {:.2}, experimentell) – für die Stabilität robust herausgerechnet.", v, NOISE_OUTLIER_RATIO_MAX)
            } else {
                format!("Ausreißeranteil statistisch erhöht (Anteil {:.2}; Ziel ≤ {:.2}, weitere Warnschwelle {:.2}, experimentell): einzelne laute Frames, kein technischer Fehler. Technisch brauchbares Signal: du kannst mit Hinweis fortfahren oder erneut messen.", v, NOISE_OUTLIER_RATIO_MAX, NOISE_OUTLIER_WARN_MAX_RATIO)
            }
        }
        "noise_relative_dips_max" => {
            if gate.passed {
                format!("Relative Pegelabfälle gering (Anteil {:.3}, Ziel ≤ {:.2}, experimentell) – statistische Pegelauffälligkeit, keine technische Unterbrechung.", v, NOISE_RELATIVE_DIP_RATIO_MAX)
            } else {
                format!("Relative Pegelabfälle statistisch erhöht (Anteil {:.3}; Ziel ≤ {:.2}, weitere Warnschwelle {:.2}, experimentell): Frames mehr als 15 dB unter dem aktiven Median, aber weder fehlend noch digital stumm – keine technische Signalunterbrechung. Technisch brauchbares Signal: du kannst mit Hinweis fortfahren oder erneut messen.", v, NOISE_RELATIVE_DIP_RATIO_MAX, NOISE_RELATIVE_DIP_WARN_MAX_RATIO)
            }
        }
        "noise_speech_max" => {
            if gate.passed {
                format!("Sprachanteil gering während der Grundrauschmessung (Anteil {:.2}, Ziel ≤ {:.2}).", v, NOISE_SPEECH_RATIO_MAX)
            } else {
                format!("Während der Grundrauschmessung wurde zu viel Sprache erkannt (Anteil {:.2}, höchstens {:.2}): Sprachkontamination, kein Warnpfad. Bitte still sein und erneut messen.", v, NOISE_SPEECH_RATIO_MAX)
            }
        }
        "noise_missing_frames_max" => {
            if gate.passed {
                "Alle erwarteten Frames empfangen.".to_string()
            } else {
                format!("Es fehlen {:.0} Frames: Die Aufnahme hat das Messfenster nicht durchgehend geliefert. Bitte Mikrofon/USB-Verbindung prüfen und erneut messen.", v)
            }
        }
        "noise_audio_errors_max" => {
            if gate.passed {
                "Keine Audiofehler (CPAL) im Messlauf.".to_string()
            } else {
                format!("{:.0} Audiofehler (CPAL) im Messlauf: Die Aufnahme meldete während der Messung Fehler. Bitte Mikrofon/USB-Verbindung prüfen und erneut messen.", v)
            }
        }
        "noise_zero_frames_max" => {
            if gate.passed {
                "Keine echten digitalen Nullwerte.".to_string()
            } else {
                format!("{:.0} echte digitale Nullwerte (alle Samples exakt 0.0): Hinweis auf Stummschaltung, Signalunterdrückung oder Aufnahmefehler – nicht bestätigt. Bitte erneut messen.", v)
            }
        }
        "noise_active_reference_valid" => {
            if gate.passed {
                "Aktive Referenz belastbar (genug Frames ≥ −120 dBFS, nicht null).".to_string()
            } else {
                "Aktive Referenz nicht belastbar: zu wenige aktive Frames (mindestens 5 Frames und 20 % nicht-null Frames ≥ −120 dBFS nötig). Keine ausreichende Messgrundlage; bitte erneut messen.".to_string()
            }
        }
        "noise_interruptions_max" => {
            if gate.passed {
                format!("Technische Signalunterbrechungen gering (Anteil {:.3}, höchstens {:.2}, experimentell; nur fehlende, Null- und nahezu stumme Frames).", v, NOISE_INTERRUPTION_RATIO_MAX)
            } else {
                format!("Technische Signalunterbrechungen (Anteil {:.3}, höchstens {:.2}, experimentell): fehlende Frames, echte Nullwerte oder nahezu stumme Frames (< −120 dBFS) – nicht relative Pegelabfälle. Bitte Mikrofon/USB-Verbindung prüfen oder erneut messen.", v, NOISE_INTERRUPTION_RATIO_MAX)
            }
        }
        "noise_silence_max" => {
            if gate.passed {
                format!("Stille-Anteil unauffällig (Anteil absolut stiller Frames {:.2}, höchstens {:.2}, experimentell).", v, NOISE_SILENCE_RATIO_MAX)
            } else {
                format!("Hoher Anteil absolut stiller oder nahezu stummer Frames (Anteil {:.2}, höchstens {:.2}, experimentell). Mögliche Stille oder Signalunterdrückung (z. B. Noise Gate) – nicht bestätigt. Bitte erneut messen.", v, NOISE_SILENCE_RATIO_MAX)
            }
        }
        "noise_interruption_longest_max" => {
            if gate.passed {
                format!("Längste technische Signalunterbrechung kurz ({:.0} ms, höchstens {} ms, experimentell).", v, NOISE_INTERRUPTION_LONGEST_MAX_MS)
            } else {
                format!("Längste technische Signalunterbrechung zu lang ({:.0} ms, höchstens {} ms, experimentell): fehlende oder absolut stumme Frames. Bitte Mikrofon/USB-Verbindung prüfen oder erneut messen.", v, NOISE_INTERRUPTION_LONGEST_MAX_MS)
            }
        }
        "speech_ratio_min" => {
            if gate.passed {
                format!("Sprachanteil gut ({:.0} %).", v * 100.0)
            } else {
                format!("Zu wenig Sprache erkannt ({:.0} %, mindestens {:.0} %). Bitte den Testsatz vollständig und in normaler Lautstärke sprechen.", v * 100.0, SPEECH_RATIO_MIN * 100.0)
            }
        }
        "tempo_plausible" => {
            if gate.passed {
                format!("Sprechtempo gut ({v:.1} Silben pro Sekunde).")
            } else {
                format!("Sprechtempo unplausibel ({v:.1} Silben pro Sekunde, erwartet {TEMPO_MIN:.1} bis {TEMPO_MAX:.1}). Bitte die drei Sätze in natürlichem Tempo sprechen.")
            }
        }
        "pause_min" => {
            if gate.passed {
                format!("Pause zwischen den Sätzen erkannt ({:.0} ms).", v)
            } else {
                "Keine Pause zwischen den Sätzen erkannt. Bitte zwischen den Sätzen kurz innehalten.".to_string()
            }
        }
        "echo_suppression_min" => {
            if gate.passed {
                format!("Echo gut unterdrückt ({v:.1} dB).")
            } else {
                format!("Echo zu stark ({v:.1} dB, mindestens {ECHO_SUPPRESSION_MIN_DB:.1} dB nötig). Bitte Abstand zwischen Lautsprecher und Mikrofon prüfen.")
            }
        }
        "echo_probe_duration" => {
            if gate.passed {
                format!("Testton vollständig wiedergegeben ({v:.0} ms).")
            } else {
                "Testton wurde nicht vollständig wiedergegeben. Bitte Ausgabegerät prüfen und wiederholen.".to_string()
            }
        }
        other => {
            if gate.passed {
                format!("Gate {other} bestanden.")
            } else {
                format!("Gate {other} nicht bestanden.")
            }
        }
    };
    Feedback { gate: gate.id.clone(), passed: gate.passed, message }
}

/// Explicit failure when a measurement step received no usable frames.
pub fn evaluate_failure(gate_id: &str, message: &str) -> StepEvaluation {
    StepEvaluation {
        passed: false,
        gates: vec![GateResult {
            id: gate_id.to_string(),
            passed: false,
            value: 0.0,
            min: Some(1.0),
            max: None,
            warn_max: None,
        }],
        feedback: vec![Feedback {
            gate: gate_id.to_string(),
            passed: false,
            message: message.to_string(),
        }],
    }
}

fn round_ratio(v: f32) -> f32 {
    (v * 1_000_000.0).round() / 1_000_000.0
}

pub fn evaluate_noise(summary: &NoiseSummary) -> StepEvaluation {
    StepEvaluation::from(vec![
        GateResult::max_stat(
            "noise_stability_max",
            round1(summary.stability_db),
            NOISE_STABILITY_MAX_DB,
            NOISE_STABILITY_WARN_MAX_DB,
        ),
        GateResult::max("clipping_max", summary.clipping_ratio, CLIPPING_MAX_RATIO),
        GateResult::max_stat(
            "noise_outliers_max",
            summary.outlier_ratio,
            NOISE_OUTLIER_RATIO_MAX,
            NOISE_OUTLIER_WARN_MAX_RATIO,
        ),
        GateResult::max_stat(
            "noise_relative_dips_max",
            round_ratio(summary.quiet_ratio),
            NOISE_RELATIVE_DIP_RATIO_MAX,
            NOISE_RELATIVE_DIP_WARN_MAX_RATIO,
        ),
        GateResult::max("noise_speech_max", summary.speech_ratio, NOISE_SPEECH_RATIO_MAX),
        GateResult::max("noise_silence_max", summary.silent_ratio, NOISE_SILENCE_RATIO_MAX),
        GateResult::max("noise_missing_frames_max", summary.missing_frames as f32, 0.0),
        GateResult::max("noise_audio_errors_max", summary.audio_errors as f32, 0.0),
        GateResult::max("noise_zero_frames_max", summary.zero_frames as f32, 0.0),
        GateResult::min(
            "noise_active_reference_valid",
            if summary.active_reference_valid { 1.0 } else { 0.0 },
            1.0,
        ),
        GateResult::max(
            "noise_interruptions_max",
            round_ratio(summary.interruption_ratio),
            NOISE_INTERRUPTION_RATIO_MAX,
        ),
        GateResult::max(
            "noise_interruption_longest_max",
            summary.longest_interruption_ms as f32,
            NOISE_INTERRUPTION_LONGEST_MAX_MS as f32,
        ),
    ])
}

/// True for the statistical criteria that may be accepted through the explicit
/// warning path. `max` remains the Suitable target; `warn_max` is documented
/// separately and is never converted into a hard limit.
pub fn is_statistical_gate(id: &str) -> bool {
    matches!(id, "noise_stability_max" | "noise_outliers_max" | "noise_relative_dips_max")
}

/// Evaluation after the user explicitly accepted a Limited measurement. All
/// hard criteria must pass by construction (class Limited); statistical gates
/// keep their target max and warn_max values and are marked as accepted
/// warnings in the feedback texts.
pub fn evaluate_noise_accepted(summary: &NoiseSummary) -> StepEvaluation {
    let limited = classify_noise(summary) == NoiseClass::Limited;
    let mut ev = evaluate_noise(summary);
    if !limited {
        ev.passed = false;
        return ev;
    }
    let hard_ok = ev
        .gates
        .iter()
        .filter(|g| !is_statistical_gate(&g.id))
        .all(|g| g.passed);
    ev.passed = hard_ok;
    if ev.passed {
        for f in ev.feedback.iter_mut() {
            if is_statistical_gate(&f.gate) && !f.passed {
                f.passed = true;
                f.message = format!("Mit Hinweis fortgesetzt (eingeschränkt geeignet): {}", f.message);
            }
        }
    }
    ev
}

pub fn evaluate_speech(summary: &SpeechSummary) -> StepEvaluation {
    StepEvaluation::from(vec![
        GateResult::max("clipping_max", summary.clipping_ratio, CLIPPING_MAX_RATIO),
        GateResult::min("snr_min", round1(summary.snr_db), SNR_MIN_DB),
        GateResult::min("speech_ratio_min", (summary.speech_ratio * 1000.0).round() / 1000.0, SPEECH_RATIO_MIN),
    ])
}

pub fn evaluate_tempo(summary: &TempoSummary) -> StepEvaluation {
    StepEvaluation::from(vec![
        GateResult::max("clipping_max", summary.clipping_ratio, CLIPPING_MAX_RATIO),
        GateResult::range("tempo_plausible", round1(summary.syllables_per_second), TEMPO_MIN, TEMPO_MAX),
        GateResult::min("pause_min", summary.pause_count as f32, PAUSE_MIN_COUNT as f32),
    ])
}

/// Echo suppression = playback digital level minus microphone residual level.
/// Higher is better; never negative.
pub fn suppression_db(playback_level_dbfs: f32, mic_level_dbfs: f32) -> f32 {
    round1((playback_level_dbfs - mic_level_dbfs).max(0.0))
}

pub fn evaluate_echo(duration_ms: u32, suppression_db: f32) -> StepEvaluation {
    StepEvaluation::from(vec![
        GateResult::min("echo_probe_duration", duration_ms as f32, ECHO_PROBE_MIN_MS as f32),
        GateResult::min("echo_suppression_min", round1(suppression_db), ECHO_SUPPRESSION_MIN_DB),
    ])
}

/// Aggregate gates from all completed steps (unique IDs, first occurrence wins).
pub fn aggregate(steps: &[StepEvaluation]) -> Vec<GateResult> {
    let mut out: Vec<GateResult> = Vec::new();
    for step in steps {
        for gate in &step.gates {
            if !out.iter().any(|g| g.id == gate.id) {
                out.push(gate.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(stability: f32, clipping: f32) -> NoiseSummary {
        NoiseSummary {
            duration_ms: 3000,
            noise_floor_dbfs: -60.0,
            stability_db: stability,
            block_range_db: stability,
            outlier_frames: 0,
            outlier_ratio: 0.0,
            outlier_excess_db: 0.0,
            speech_ratio: 0.0,
            peak_dbfs: -50.0,
            clipping_ratio: clipping,
            active_reference_valid: true,
            active_frames: 100,
            active_ratio: 1.0,
            active_median_dbfs: -60.0,
            ..NoiseSummary::default()
        }
    }

    #[test]
    fn silence_criterion_is_independent_and_does_not_claim_a_noise_gate() {
        let mut quiet_room = noise(1.0, 0.0);
        quiet_room.active_median_dbfs = -80.0;
        quiet_room.noise_floor_dbfs = -80.0;
        assert!(evaluate_noise(&quiet_room).passed, "a quiet room stays valid");
        let mut silent = noise(1.0, 0.0);
        silent.silent_ratio = 0.83;
        let ev = evaluate_noise(&silent);
        assert!(!ev.passed);
        let g = ev.gates.iter().find(|g| g.id == "noise_silence_max").unwrap();
        assert!(!g.passed);
        let fb = ev.feedback.iter().find(|f| f.gate == "noise_silence_max").unwrap();
        assert!(fb.message.contains("nicht bestätigt"), "{}", fb.message);
        assert_eq!(classify_noise(&silent), NoiseClass::Unsuitable);
        // Invalid active reference also fails the silence criterion.
        let mut invalid = noise(1.0, 0.0);
        invalid.active_reference_valid = false;
        assert!(!evaluate_noise(&invalid).passed);
        assert_eq!(classify_noise(&invalid), NoiseClass::Unsuitable);
        // 30 % silence is still acceptable in a quiet room.
        let mut edge = noise(1.0, 0.0);
        edge.silent_ratio = NOISE_SILENCE_RATIO_MAX;
        assert!(evaluate_noise(&edge).passed);
    }

    #[test]
    fn t_cal_07_gate_boundaries_noise_and_speech() {
        assert!(evaluate_noise(&noise(6.0, 0.01)).passed, "exact bounds pass");
        let failing = evaluate_noise(&noise(6.1, 0.0));
        assert!(!failing.passed);
        assert_eq!(failing.gates[0].id, "noise_stability_max");
        assert!(failing.feedback.iter().any(|f| !f.passed && f.message.contains("grenzwertig")));
        let too_high = evaluate_noise(&noise(9.1, 0.0));
        assert!(!too_high.passed);
        assert!(too_high.feedback.iter().any(|f| !f.passed && f.message.contains("zu unruhig")));
        assert!(too_high.feedback.iter().any(|f| f.message.contains("mit Hinweis fortfahren")), "noise gate wording must stay concrete");
        assert!(!evaluate_noise(&noise(1.0, 0.0101)).passed);
        // Outlier and speech gates are part of the noise evaluation.
        let mut outliers = noise(1.0, 0.0);
        outliers.outlier_ratio = 0.06;
        assert!(!evaluate_noise(&outliers).passed);
        let mut spoken = noise(1.0, 0.0);
        spoken.speech_ratio = 0.11;
        let ev = evaluate_noise(&spoken);
        assert!(!ev.passed);
        assert!(ev.feedback.iter().any(|f| f.gate == "noise_speech_max" && !f.passed));

        // Three quality levels: Suitable (Stable) / Limited / Unsuitable.
        assert_eq!(classify_noise(&noise(6.0, 0.0)), NoiseClass::Stable);
        assert_eq!(classify_noise(&noise(6.1, 0.0)), NoiseClass::Limited);
        assert_eq!(classify_noise(&noise(9.0, 0.0)), NoiseClass::Limited);
        // Exceeding 9 dB alone is still Limited, never automatically Unsuitable.
        assert_eq!(classify_noise(&noise(9.1, 0.0)), NoiseClass::Limited);
        assert_eq!(classify_noise(&noise(25.0, 0.0)), NoiseClass::Limited);
        // Outliers and relative dips above target are statistical -> Limited.
        assert_eq!(classify_noise(&outliers), NoiseClass::Limited);
        let mut dip = noise(1.0, 0.0);
        dip.quiet_ratio = 0.03;
        assert_eq!(classify_noise(&dip), NoiseClass::Limited);
        // Hard criteria and speech contamination always mean Unsuitable.
        assert_eq!(classify_noise(&noise(1.0, 0.0101)), NoiseClass::Unsuitable);
        assert_eq!(classify_noise(&spoken), NoiseClass::Unsuitable);
        for mutate in [
            (|s: &mut NoiseSummary| s.missing_frames = 1) as fn(&mut NoiseSummary),
            |s: &mut NoiseSummary| s.audio_errors = 1,
            |s: &mut NoiseSummary| s.zero_frames = 1,
            |s: &mut NoiseSummary| s.silent_ratio = 0.31,
            |s: &mut NoiseSummary| s.active_reference_valid = false,
            |s: &mut NoiseSummary| s.interruption_ratio = 0.03,
            |s: &mut NoiseSummary| s.longest_interruption_ms = 180,
        ] {
            let mut hard = noise(1.0, 0.0);
            mutate(&mut hard);
            assert_eq!(classify_noise(&hard), NoiseClass::Unsuitable);
            assert!(!evaluate_noise_accepted(&hard).passed, "warning path must never bypass hard criteria");
        }

        // Explicitly accepted Limited measurement passes; max remains 6 dB and
        // warn_max stays documented as separate warning threshold.
        let accepted = evaluate_noise_accepted(&noise(7.5, 0.0));
        assert!(accepted.passed, "{accepted:?}");
        let gate = accepted.gates.iter().find(|g| g.id == "noise_stability_max").unwrap();
        assert_eq!(gate.max, Some(NOISE_STABILITY_MAX_DB));
        assert_eq!(gate.warn_max, Some(NOISE_STABILITY_WARN_MAX_DB));
        assert!(accepted.feedback.iter().any(|f| f.passed && f.message.contains("eingeschränkt geeignet")));
        assert!(evaluate_noise_accepted(&noise(9.1, 0.0)).passed, ">9 dB alone stays warning-capable");
        assert!(evaluate_noise_accepted(&outliers).passed, "one/dip statistical outlier stays warning-capable");
        let mut high_outliers = noise(1.0, 0.0);
        high_outliers.outlier_ratio = 0.12;
        assert_eq!(classify_noise(&high_outliers), NoiseClass::Limited);
        assert!(evaluate_noise_accepted(&high_outliers).passed);
        assert!(evaluate_noise_accepted(&dip).passed, "relative dips stay warning-capable");
        assert!(!evaluate_noise_accepted(&spoken).passed, "speech contamination has no warning path");

        let base = SpeechSummary {
            duration_ms: 5000,
            noise_floor_dbfs: -60.0,
            speech_level_dbfs: -45.0,
            snr_db: 15.0,
            speech_ratio: 0.5,
            peak_dbfs: -10.0,
            clipping_ratio: 0.0,
            active_ms: 2500,
        };
        assert!(evaluate_speech(&base).passed, "exact speech bounds pass");
        let mut snr_low = base.clone();
        snr_low.snr_db = 14.9;
        let ev = evaluate_speech(&snr_low);
        assert!(!ev.passed);
        assert!(ev.feedback.iter().any(|f| f.gate == "snr_min" && f.message.contains("Zu leise")));
        let mut ratio_low = base.clone();
        ratio_low.speech_ratio = 0.49;
        let ev = evaluate_speech(&ratio_low);
        assert!(!ev.passed);
        assert!(ev.feedback.iter().any(|f| f.gate == "speech_ratio_min" && !f.passed));
        let mut clipped = base.clone();
        clipped.clipping_ratio = 0.0101;
        assert!(!evaluate_speech(&clipped).passed);
    }

    #[test]
    fn t_cal_07_gate_boundaries_tempo_and_echo() {
        let base = TempoSummary {
            duration_ms: 10_000,
            noise_floor_dbfs: -60.0,
            speech_level_dbfs: -22.0,
            speech_ratio: 0.7,
            syllables: 20,
            syllables_per_second: 2.5,
            pause_count: 1,
            pause_p50_ms: 350,
            pause_p90_ms: 400,
            peak_dbfs: -6.0,
            clipping_ratio: 0.0,
        };
        assert!(evaluate_tempo(&base).passed);
        let mut fast = base.clone();
        fast.syllables_per_second = 7.0;
        assert!(evaluate_tempo(&fast).passed);
        fast.syllables_per_second = 7.1;
        let ev = evaluate_tempo(&fast);
        assert!(!ev.passed);
        assert!(ev.feedback.iter().any(|f| f.gate == "tempo_plausible" && f.message.contains("unplausibel")));
        let mut slow = base.clone();
        slow.syllables_per_second = 2.4;
        assert!(!evaluate_tempo(&slow).passed);
        let mut no_pause = base.clone();
        no_pause.pause_count = 0;
        let ev = evaluate_tempo(&no_pause);
        assert!(!ev.passed);
        assert!(ev.feedback.iter().any(|f| f.gate == "pause_min" && !f.passed));

        assert_eq!(suppression_db(-18.0, -80.0), 62.0);
        assert_eq!(suppression_db(-80.0, -18.0), 0.0);
        assert!(evaluate_echo(1800, 6.0).passed);
        let ev = evaluate_echo(1800, 5.9);
        assert!(!ev.passed);
        assert!(ev.feedback.iter().any(|f| f.gate == "echo_suppression_min" && !f.passed));
        assert!(!evaluate_echo(200, 20.0).passed);
    }

    #[test]
    fn aggregate_keeps_unique_ids() {
        let a = evaluate_noise(&noise(1.0, 0.0));
        let b = evaluate_noise(&noise(2.0, 0.0));
        assert_eq!(a.gates.len(), 12, "3 statistical, clipping, speech, silence, missing, audio, zero, active ref, interruptions, longest");
        let agg = aggregate(&[a, b]);
        // Both evaluations share the same twelve gate ids; no duplicates are kept.
        assert_eq!(agg.len(), 12);
        assert_eq!(agg.iter().filter(|g| g.id == "noise_stability_max").count(), 1);
        assert_eq!(agg[0].value, 1.0);
    }

    #[test]
    fn experimental_noise_bounds_are_documented_and_stable() {
        // Guard rails for the experimental 6 dB / 9 dB limits: changing them
        // requires an explicit test update.
        assert_eq!(NOISE_STABILITY_MAX_DB, 6.0);
        assert_eq!(NOISE_STABILITY_WARN_MAX_DB, 9.0);
        assert!(NOISE_OUTLIER_RATIO_MAX > 0.0 && NOISE_OUTLIER_RATIO_MAX <= 0.1);
        assert_eq!(NOISE_OUTLIER_WARN_MAX_RATIO, 0.10);
        assert_eq!(NOISE_RELATIVE_DIP_RATIO_MAX, 0.02);
        assert_eq!(NOISE_RELATIVE_DIP_WARN_MAX_RATIO, 0.10);
        assert!(NOISE_SPEECH_RATIO_MAX > 0.0 && NOISE_SPEECH_RATIO_MAX <= 0.2);
        assert_eq!(NOISE_INTERRUPTION_RATIO_MAX, 0.02);
        assert_eq!(NOISE_INTERRUPTION_LONGEST_MAX_MS, 150);
        assert_eq!(NOISE_SILENCE_RATIO_MAX, 0.30);
        assert_eq!(crate::calibration::meter::NOISE_DROPOUT_REL_DB, 15.0);
        assert_eq!(crate::calibration::meter::SILENCE_MAX_DBFS, -120.0);
        assert_eq!(crate::calibration::meter::DIAG_FLOOR_DBFS, -140.0);
    }

    #[test]
    fn noise_interruption_gates_are_independent_of_stability() {
        // Steady noise with 10% single-frame dropouts: stability values are fine,
        // the independent interruption gate must fail.
        let mut dropouts = noise(1.0, 0.0);
        dropouts.interruption_ratio = 0.10;
        dropouts.longest_interruption_ms = 30;
        let ev = evaluate_noise(&dropouts);
        assert!(!ev.passed);
        assert!(ev.feedback.iter().any(|f| f.gate == "noise_interruptions_max" && !f.passed));
        assert!(ev.feedback.iter().any(|f| f.gate == "noise_interruption_longest_max" && f.passed));
        assert_eq!(classify_noise(&dropouts), NoiseClass::Unsuitable);
        // A single long gap fails the longest gate while the ratio stays low.
        let mut gap = noise(1.0, 0.0);
        gap.interruption_ratio = 0.01;
        gap.longest_interruption_ms = 180;
        let ev = evaluate_noise(&gap);
        assert!(!ev.passed);
        assert!(ev.feedback.iter().any(|f| f.gate == "noise_interruption_longest_max" && !f.passed));
        // Exact bounds pass and stay classifiable as stable.
        let mut edge = noise(1.0, 0.0);
        edge.interruption_ratio = NOISE_INTERRUPTION_RATIO_MAX;
        edge.longest_interruption_ms = NOISE_INTERRUPTION_LONGEST_MAX_MS;
        assert!(evaluate_noise(&edge).passed);
        assert_eq!(classify_noise(&edge), NoiseClass::Stable);
        // Only interruption, no stability issue: cannot be saved by the warning path.
        assert!(!evaluate_noise_accepted(&dropouts).passed);
    }
}
