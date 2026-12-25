use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeMatch {
    pub matched: bool,
    pub phrase: Option<String>,
    pub command: Option<String>,
}

fn normalize_token(token: &str) -> String {
    token
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase()
}

/// Text-level wake-word gate. The transcript comes from the local STT provider;
/// no network or extra model is involved.
pub fn match_wake_phrase(transcript: &str, phrases: &[String]) -> WakeMatch {
    let words: Vec<&str> = transcript.split_whitespace().collect();
    if words.is_empty() {
        return WakeMatch {
            matched: false,
            phrase: None,
            command: None,
        };
    }
    let normalized: Vec<String> = words.iter().map(|w| normalize_token(w)).collect();
    let mut candidates: Vec<Vec<String>> = phrases
        .iter()
        .map(|p| p.split_whitespace().map(normalize_token).filter(|t| !t.is_empty()).collect())
        .filter(|p: &Vec<String>| !p.is_empty())
        .collect();
    // Prefer the longest matching phrase ("hey jarvis" before "jarvis").
    candidates.sort_by_key(|p| std::cmp::Reverse(p.len()));

    for phrase_tokens in candidates {
        if normalized.len() >= phrase_tokens.len()
            && normalized[..phrase_tokens.len()] == phrase_tokens[..]
        {
            let rest = words[phrase_tokens.len()..].join(" ");
            let command = rest
                .trim()
                .trim_start_matches(|c: char| matches!(c, ',' | '.' | '!' | '?' | ';' | ':' | '-' | '–' | '—'))
                .trim()
                .to_string();
            return WakeMatch {
                matched: true,
                phrase: Some(phrase_tokens.join(" ")),
                command: if command.is_empty() { None } else { Some(command) },
            };
        }
    }
    WakeMatch {
        matched: false,
        phrase: None,
        command: None,
    }
}

// ------------------------------------------------------------- barge-in stops

const STOP_PHRASES: &[&str] = &[
    "stopp",
    "stop",
    "halt",
    "pause",
    "warte",
    "warte mal",
    "warten",
    "warte kurz",
    "moment",
    "moment mal",
    "einen moment",
    "einen moment mal",
    "kurz warten",
    "sei still",
    "sei leise",
    "ruhe",
    "abbrechen",
    "brich ab",
    "genug",
    "aufhören",
    "hör auf",
    "hoer auf",
    "stopp mal",
    "stop mal",
    "stopp jetzt",
    "lass gut sein",
    // V06B-HF02: local STT confusions observed for a short clipped "Stopp"
    // during real barge-in playback (22.78-24.85 s buffer): starb./storb./stock.
    "starb",
    "storb",
    "stock",
];

/// V06C-EARLY ADR-04: standard interruption phrases added to the base list.
/// Exact whole utterance, at most 4 words, barge-in context only.
/// "das reicht" was already a conversation-end phrase; in barge-in it ends the
/// running answer here.
pub const STOP_PHRASES_ADDED: &[&str] = &[
    "wait",
    "hold on",
    "hör mal kurz auf",
    "hoer mal kurz auf",
    "das reicht",
];

fn normalized_words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(normalize_token)
        .filter(|t| !t.is_empty())
        .collect()
}

/// True if the whole utterance is a short stop command ("Stopp.", "Warte mal.").
/// These utterances stop JARVIS immediately and are never sent to the brain.
pub fn is_stop_phrase(text: &str) -> bool {
    is_stop_phrase_with_standard(text, true)
}

/// V06C-EARLY: `include_standard=false` keeps only the pre-ADR-04 phrases
/// (calibration profile `phrases.use_standard`).
pub fn is_stop_phrase_with_standard(text: &str, include_standard: bool) -> bool {
    let words = normalized_words(text);
    if words.is_empty() || words.len() > 4 {
        return false;
    }
    let joined = words.join(" ");
    STOP_PHRASES.iter().any(|p| *p == joined)
        || (include_standard && STOP_PHRASES_ADDED.iter().any(|p| *p == joined))
}

/// V04C: short spoken phrases that naturally end a conversation without a
/// new brain/TTS turn (only an exact phrase match avoids cutting real questions).
pub fn is_conversation_end(text: &str, phrases: &[String]) -> bool {
    let words = normalized_words(text);
    if words.is_empty() || words.len() > 5 {
        return false;
    }
    let joined = words.join(" ");
    phrases.iter().any(|p| {
        let normalized = normalized_words(p).join(" ");
        !normalized.is_empty() && normalized == joined
    })
}

// -------------------------------------------------------------- clarification

const TIME_CUES: &[&str] = &[
    "gerade eben",
    "gerade jetzt",
    "gerade mal",
    "gerade noch",
    "gerade erst",
    "gerade läuft",
    "gerade laeuft",
    "gerade aktiv",
    "gerade am",
    "gerade nicht",
    "gerade keine",
    "gerade kein",
    "gerade wenig",
    "gerade viel",
];

const HARDWARE_NOUNS: &[&str] = &[
    "temperatur",
    "cpu",
    "gpu",
    "lüfter",
    "luefter",
    "last",
    "ram",
    "vram",
    "status",
    "system",
    "festplatte",
    "netzwerk",
    "gerät",
    "geraet",
    "geräte",
    "speicher",
    "takt",
    "auslastung",
    "drehzahl",
    "leistung",
    "verbrauch",
    "warm",
    "heiß",
    "heiss",
    "kalt",
];

const DETERMINERS: &[&str] = &[
    "das", "dem", "den", "des", "der", "die", "mein", "meine", "meinem", "meinen", "meiner",
    "kein", "keine", "keinem", "keinen", "vom", "am", "im", "beim", "zum", "zur",
];

const AUX_AFTER_GERADE: &[&str] = &[
    "ist", "sind", "hat", "haben", "läuft", "laeuft", "meldet", "zeigt", "wird", "werden",
    "klingt", "liegt", "steckt", "hängt", "haengt", "gibt", "es",
];

/// Conservative clarification heuristic for transcripts that are likely STT
/// misrecognitions. The engine asks back instead of sending a guessed text to
/// the brain (V02 lesson: "Gerät" was transcribed as "Gerade" and JARVIS
/// answered about a geometric line).
pub fn clarification_for(text: &str) -> Option<String> {
    let words = normalized_words(text);
    if words.is_empty() {
        return Some("Das habe ich nicht verstanden. Bitte sag es noch einmal.".to_string());
    }
    let joined = words.join(" ");

    // 1) "Gerade" where "Gerät" was probably meant:
    //    determiner + "gerade" (+ optional auxiliary/end) plus a hardware noun.
    let has_hardware_noun = words.iter().any(|w| HARDWARE_NOUNS.contains(&w.as_str()));
    let has_time_cue = TIME_CUES.iter().any(|cue| joined.contains(cue));
    if has_hardware_noun && words.iter().any(|w| w == "gerade") && !has_time_cue {
        for (idx, w) in words.iter().enumerate() {
            if w != "gerade" || idx == 0 {
                continue;
            }
            let prev = words[idx - 1].as_str();
            if !DETERMINERS.contains(&prev) {
                continue;
            }
            let next = words.get(idx + 1).map(|s| s.as_str());
            let next_ok = match next {
                None => true,
                Some(n) => AUX_AFTER_GERADE.contains(&n),
            };
            if next_ok {
                return Some(
                    "Meintest du das Gerät? Ich habe gerade als Gerät verstanden. Bitte sag es noch einmal deutlicher."
                        .to_string(),
                );
            }
        }
    }

    // V06B-HF01: no blanket rejection of short utterances. "Ja", "Nein",
    // "Stopp", "Warum?", "Temperatur" or a name are valid turns; the brain
    // receives them with the conversation context. Only content-free
    // fragments are not sent to the brain.
    if !text.chars().any(|c| c.is_alphanumeric()) {
        return Some("Das habe ich nicht verstanden. Bitte sag es noch einmal.".to_string());
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phrases() -> Vec<String> {
        vec![
            "hey jarvis".to_string(),
            "jarvis".to_string(),
            "hey ferrum".to_string(),
            "ferrum".to_string(),
        ]
    }

    #[test]
    fn matches_wake_phrase_with_command() {
        let m = match_wake_phrase("Hey Jarvis, wie warm ist die Grafikkarte?", &phrases());
        assert!(m.matched);
        assert_eq!(m.phrase.as_deref(), Some("hey jarvis"));
        assert_eq!(m.command.as_deref(), Some("wie warm ist die Grafikkarte?"));
    }

    #[test]
    fn matches_short_wake_phrase() {
        let m = match_wake_phrase("Jarvis, Status bitte.", &phrases());
        assert!(m.matched);
        assert_eq!(m.phrase.as_deref(), Some("jarvis"));
        assert_eq!(m.command.as_deref(), Some("Status bitte."));
    }

    #[test]
    fn wake_phrase_alone_has_no_command() {
        let m = match_wake_phrase("Hey Jarvis!", &phrases());
        assert!(m.matched);
        assert!(m.command.is_none());
    }

    #[test]
    fn ignores_speech_without_wake_word() {
        let m = match_wake_phrase("Wie ist der Systemstatus?", &phrases());
        assert!(!m.matched);
        assert!(m.command.is_none());
    }

    #[test]
    fn does_not_match_in_the_middle() {
        let m = match_wake_phrase("Sag Jarvis bitte Hallo", &phrases());
        assert!(!m.matched);
    }

    #[test]
    fn alternative_wake_phrases_are_configurable() {
        let custom = vec!["hallo ferrum".to_string(), "hey ferrum".to_string()];
        let m = match_wake_phrase("Hallo Ferrum, bitte Status.", &custom);
        assert!(m.matched);
        assert_eq!(m.phrase.as_deref(), Some("hallo ferrum"));
        assert_eq!(m.command.as_deref(), Some("bitte Status."));
        assert!(!match_wake_phrase("Hey Jarvis, Status.", &custom).matched);
    }

    #[test]
    fn conversation_end_phrases_match_exact_short_utterances() {
        let phrases: Vec<String> = ["danke", "danke schön", "danke schoen", "das war's", "ende"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(is_conversation_end("Danke!", &phrases));
        assert!(is_conversation_end("Danke schoen.", &phrases));
        assert!(is_conversation_end("Das war's.", &phrases));
        assert!(is_conversation_end("Ende", &phrases));
        assert!(!is_conversation_end("Danke, wie ist die Temperatur?", &phrases));
        assert!(!is_conversation_end("Status bitte", &phrases));
        assert!(!is_conversation_end("", &phrases));
    }

    #[test]
    fn stop_phrases() {
        for s in [
            "Stopp.",
            "Stop!",
            "Warte mal.",
            "Warte!",
            "Halt.",
            "Moment mal.",
            "Brich ab.",
            "Sei still.",
            "Hör auf!",
            "Starb.",
            "Storb.",
            "Stock.",
            "Wait.",
            "Hold on!",
            "Hör mal kurz auf.",
            "Hoer mal kurz auf",
            "Das reicht.",
            "Genug.",
        ] {
            assert!(is_stop_phrase(s), "erwartet Stopp-Phrase: {s}");
        }
        for s in [
            "Nein, ich meinte die CPU.",
            "Stopp die Musik bitte nicht.",
            "Wie ist der Status?",
            "Warte mal, wie warm ist die GPU?",
            "Die Antwort war falsch.",
            "Hold on, was ist der Status?",
            "Wait, wie ist der Status?",
            "Das reicht mir noch nicht, bitte mehr Details.",
            "Hör mal kurz auf die Musik.",
        ] {
            assert!(!is_stop_phrase(s), "keine reine Stopp-Phrase: {s}");
        }
    }

    #[test]
    fn clarification_flags_gerade_as_geraet_in_hardware_questions() {
        for s in [
            "Wie ist die Temperatur vom gerade?",
            "Wie ist der Status vom gerade?",
            "Wie warm ist das gerade?",
            "Was zeigt der Lüfter vom gerade?",
        ] {
            let c = clarification_for(s);
            assert!(c.is_some(), "Klarifizierung erwartet fuer: {s}");
            assert!(c.unwrap().contains("Gerät"));
        }
    }

    #[test]
    fn clarification_allows_legitimate_gerade_and_clear_questions() {
        for s in [
            "Wie ist die Temperatur gerade?",
            "Wie warm ist die GPU gerade?",
            "Wie ist der Systemstatus?",
            "Ist das gerade die CPU?",
            "Wie warm ist das Gerät?",
            "Wie hoch ist die CPU-Last?",
        ] {
            assert!(clarification_for(s).is_none(), "keine Klarifizierung erwartet fuer: {s}");
        }
    }

    #[test]
    fn clarification_allows_short_sensible_utterances() {
        for s in ["Temperatur", "Und", "Warum?", "Ja", "Nein", "Stopp", "Status", "Danke", "CPU"] {
            assert!(clarification_for(s).is_none(), "keine Klarifizierung erwartet fuer: {s}");
        }
        assert!(clarification_for("?").is_some());
        assert!(clarification_for("...").is_some());
    }
}
