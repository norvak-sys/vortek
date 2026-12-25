//! V06C-EARLY: standard interruption phrases (ADR-04).
//!
//! The phrases live in `wake::STOP_PHRASES` / `STOP_PHRASES_ADDED`; this module exposes the
//! calibration-facing view and context rules. Recognition stays conservative:
//! exact whole utterance, at most four words, barge-in context only.

use crate::wake::{is_conversation_end, is_stop_phrase};

/// Phrases added to `STOP_PHRASES` by ADR-04.
pub const STANDARD_ADDED_PHRASES: &[&str] = &[
    "wait",
    "hold on",
    "hör mal kurz auf",
    "hoer mal kurz auf",
    "das reicht",
];

/// Answer-abort phrases in barge-in context ("das reicht" ends the running
/// answer here before the conversation-end check sees it).
pub const ANSWER_ABORT_PHRASES: &[&str] = &["das reicht", "genug"];

/// Interruption decision for a transcript in a given context.
/// `source` is the engine's utterance source (`"barge-in"`, `"wake"`, `"ptt"`, ...).
pub fn interruption_decision(source: &str, text: &str) -> bool {
    source == "barge-in" && is_stop_phrase(text)
}

pub fn is_answer_abort(text: &str) -> bool {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let joined = words.join(" ");
    ANSWER_ABORT_PHRASES.iter().any(|p| *p == joined)
}

/// Conversation-end phrases (unchanged) still apply outside barge-in.
pub fn conversation_end(text: &str, phrases: &[String]) -> bool {
    is_conversation_end(text, phrases)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t_cal_09_all_standard_phrases_match_as_whole_utterance() {
        let positives = [
            "Stopp", "Stop", "Halt", "Pause", "Warte", "Warte mal", "Warten", "Warte kurz",
            "Moment", "Moment mal", "Einen Moment", "Einen Moment mal", "Kurz warten", "Sei still",
            "Sei leise", "Ruhe", "Abbrechen", "Brich ab", "Genug", "Aufhören", "Hör auf",
            "Hoer auf", "Stopp mal", "Stop mal", "Stopp jetzt", "Lass gut sein", "Wait",
            "Hold on", "Hör mal kurz auf", "Hoer mal kurz auf", "Das reicht",
        ];
        for phrase in positives {
            assert!(is_stop_phrase(phrase), "muss treffen: {phrase}");
            assert!(interruption_decision("barge-in", phrase));
        }
        let negatives = [
            "Stopp die Musik bitte nicht.",
            "Warte mal, wie warm ist die GPU?",
            "Hold on, was ist der Status?",
            "Wait, wie ist der Status?",
            "Das reicht mir noch nicht, bitte mehr Details.",
            "Hör mal kurz auf die Musik.",
            "Stopp bitte die Musik nicht.",
        ];
        for phrase in negatives {
            assert!(!is_stop_phrase(phrase), "darf nicht treffen: {phrase}");
        }
    }

    #[test]
    fn t_cal_10_phrases_only_in_barge_in_context_and_conversation_end_unchanged() {
        assert!(!interruption_decision("wake", "Stopp"));
        assert!(!interruption_decision("ptt", "Stopp"));
        assert!(!interruption_decision("follow_up", "Warte mal"));
        assert!(interruption_decision("barge-in", "Stopp"));
        assert!(is_answer_abort("Das reicht."));
        assert!(is_answer_abort("genug"));
        assert!(!is_answer_abort("Das reicht mir noch nicht."));
        let end_phrases: Vec<String> = ["danke", "ende", "das reicht"].iter().map(|s| s.to_string()).collect();
        assert!(conversation_end("Danke!", &end_phrases));
        assert!(conversation_end("Das reicht.", &end_phrases));
        assert!(!conversation_end("Danke, wie ist die Temperatur?", &end_phrases));
    }

    #[test]
    fn added_list_matches_wake_behaviour() {
        for phrase in STANDARD_ADDED_PHRASES {
            assert!(is_stop_phrase(phrase));
        }
    }
}
