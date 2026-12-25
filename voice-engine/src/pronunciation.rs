//! V05B-HF04: central, extensible pronunciation engine.
//!
//! One shared vocabulary holds separate engine variants:
//! * Kokoro uses validated direct IPA segments for known problem words and
//!   cleaned text segments (no `(en)`/`(de)` code-switch markers) for the rest.
//! * Pocket TTS has no phoneme input and gets its own empirically checked text
//!   normalisation.
//! * Piper/general keep the legacy HF03 normaliser via `speech_intel`.
//!
//! The screen answer is never modified; only the spoken form is planned here.

use crate::speech_intel::{self, PronDictionary};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Kokoro model token vocabulary (114 symbols in `tokens.txt`; keep in sync
/// with the model directory when a future model update is approved).
pub const KOKORO_IPA_SYMBOLS: &str = " ;:, .!?—…\"()“” ̃ʣʥʦʨᵝꭧAIOQSTWYᵊabcdefhijklmnopqrstuvwxyzɑɐɒæβɔɕçɖðʤəɚɛɜɟɡɥɨɪʝɯɰŋɳɲɴøɸθœɹɾɻʁɽʂʃʈʧʊʋʌɣɤχʎʒʔˈˌːʰʲ↓→↗↘ᵻ";
pub const KOKORO_DEFAULT_VOICE: &str = "victoria";
pub const DEFAULT_SENTENCE_PAUSE_MS: u32 = 130;

// --------------------------------------------------------- custom dictionary

fn default_enabled() -> bool {
    true
}

/// User-defined entry persisted in `voice-settings.json` (no recompilation).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CustomPronunciationEntry {
    pub term: String,
    /// Direct IPA for Kokoro. Only characters from the model vocabulary are
    /// accepted; otherwise the engine falls back to text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipa_kokoro: Option<String>,
    /// Text spelling for Kokoro's text fallback / espeak path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_kokoro: Option<String>,
    /// Empirical text spelling for Pocket Jürgen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_pocket: Option<String>,
    /// Optional generic text spelling (Piper/fallback).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_general: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

impl Default for CustomPronunciationEntry {
    fn default() -> Self {
        Self {
            term: String::new(),
            ipa_kokoro: None,
            text_kokoro: None,
            text_pocket: None,
            text_general: None,
            enabled: true,
        }
    }
}

fn norm_opt(value: &Option<String>) -> Option<String> {
    value
        .as_ref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

impl CustomPronunciationEntry {
    pub fn cleaned(mut self) -> Self {
        self.term = self.term.trim().to_string();
        self.ipa_kokoro = norm_opt(&self.ipa_kokoro);
        self.text_kokoro = norm_opt(&self.text_kokoro);
        self.text_pocket = norm_opt(&self.text_pocket);
        self.text_general = norm_opt(&self.text_general);
        self
    }

    pub fn has_variant(&self) -> bool {
        self.ipa_kokoro.is_some()
            || self.text_kokoro.is_some()
            || self.text_pocket.is_some()
            || self.text_general.is_some()
    }
}

pub fn is_kokoro_ipa_supported(ipa: &str) -> bool {
    if ipa.trim().is_empty() {
        return false;
    }
    // Never allow raw code-switch markers or line breaks in direct phonemes.
    if ipa.contains('(') || ipa.contains(')') || ipa.contains('\n') || ipa.contains('\r') {
        return false;
    }
    ipa.chars().all(|c| KOKORO_IPA_SYMBOLS.contains(c))
}

fn has_marker(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("(en)") || lower.contains("(de)")
}

fn valid_term_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '+' | '.' | '/' | '&' | '\'' | '’')
}

fn validate_term(term: &str) -> Result<(), String> {
    let t = term.trim();
    if t.is_empty() {
        return Err("term darf nicht leer sein".to_string());
    }
    if t.chars().count() > 64 {
        return Err("term zu lang (max 64 Zeichen)".to_string());
    }
    if t.chars().any(|c| c.is_control()) || !t.chars().all(valid_term_char) {
        return Err("term enthaelt ungueltige Zeichen (erlaubt: Buchstaben, Ziffern, Leerzeichen, - _ + . / & ')".to_string());
    }
    if t.split_whitespace().count() > 6 {
        return Err("term: maximal 6 Woerter".to_string());
    }
    Ok(())
}

fn validate_variant_text(label: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{label} darf nicht leer sein"));
    }
    if value.chars().count() > 120 {
        return Err(format!("{label} zu lang (max 120 Zeichen)"));
    }
    if value.chars().any(|c| c.is_control()) {
        return Err(format!("{label} enthaelt Steuerzeichen"));
    }
    if has_marker(value) {
        return Err(format!("{label} darf keine Kokoro-Marker (en)/(de) enthalten"));
    }
    Ok(())
}

pub fn validate_entry(entry: &CustomPronunciationEntry) -> Result<CustomPronunciationEntry, String> {
    let cleaned = entry.clone().cleaned();
    validate_term(&cleaned.term)?;
    if let Some(ipa) = &cleaned.ipa_kokoro {
        if ipa.chars().count() > 160 {
            return Err("ipa_kokoro zu lang (max 160 Zeichen)".to_string());
        }
        if !is_kokoro_ipa_supported(ipa) {
            return Err(format!(
                "ipa_kokoro '{ipa}' enthaelt Zeichen ausserhalb des Kokoro-Vokabulars oder Marker"
            ));
        }
    }
    for (label, value) in [
        ("text_kokoro", &cleaned.text_kokoro),
        ("text_pocket", &cleaned.text_pocket),
        ("text_general", &cleaned.text_general),
    ] {
        if let Some(v) = value {
            validate_variant_text(label, v)?;
        }
    }
    if !cleaned.has_variant() {
        return Err("mindestens eine Variante (ipa_kokoro, text_kokoro, text_pocket, text_general) ist noetig".to_string());
    }
    Ok(cleaned)
}

pub fn validate_custom_entries(entries: &[CustomPronunciationEntry]) -> Result<Vec<CustomPronunciationEntry>, String> {
    if entries.len() > 200 {
        return Err("maximal 200 benutzerdefinierte Ausspracheeintraege".to_string());
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let cleaned = validate_entry(entry)?;
        let key = cleaned.term.to_lowercase();
        if !seen.insert(key) {
            return Err(format!("doppelter Begriff im Aussprachewoerterbuch: {}", cleaned.term));
        }
        out.push(cleaned);
    }
    Ok(out)
}

// ---------------------------------------------------------------- built-ins

#[derive(Debug, Clone)]
pub struct BuiltinEntry {
    pub term: &'static str,
    pub language: &'static str, // "en" | "de" | "brand"
    pub ipa_kokoro: Option<&'static str>,
    pub ipa_kokoro_en: Option<&'static str>,
    pub text_kokoro: Option<&'static str>,
    pub text_pocket: Option<&'static str>,
    pub text_general: Option<&'static str>,
}

const fn en(
    term: &'static str,
    ipa: Option<&'static str>,
    text_kokoro: Option<&'static str>,
    text_pocket: Option<&'static str>,
) -> BuiltinEntry {
    BuiltinEntry {
        term,
        language: "en",
        ipa_kokoro: ipa,
        ipa_kokoro_en: None,
        text_kokoro,
        text_pocket,
        text_general: None,
    }
}

/// Shared built-in vocabulary. Each entry carries separate IPA and text
/// variants per engine; `None` means "leave the word unchanged for this
/// engine" (safe fallback). IPA values were verified against the 178-symbol
/// Kokoro vocabulary and, where noted, the HF03 STT proxy.
pub static BUILTIN_VOCABULARY: &[BuiltinEntry] = &[
    // --- Core technical terms from HF03 (Kokoro direct IPA, Pocket text).
    en("Updates", Some("ˈʌpdeɪts"), None, Some("Apdeits")),
    en("Update", Some("ˈʌpdeɪt"), None, Some("Apdeit")),
    en("Computer", Some("kɔmpjˈuːtɜ"), None, Some("Komputer")),
    en("Computers", Some("kɔmpjˈuːtɜz"), None, Some("Komputers")),
    BuiltinEntry {
        term: "Ferrum Labs",
        language: "brand",
        ipa_kokoro: Some("fˈɛrʊm lˈɑːps"),
        ipa_kokoro_en: None,
        text_kokoro: None,
        // HF03: original text was recognised as "Ferum Labs"; no spelling
        // variant gave a clear measurable improvement -> keep original.
        text_pocket: None,
        text_general: None,
    },
    BuiltinEntry {
        term: "FERRUM",
        language: "brand",
        ipa_kokoro: Some("fˈɛrʊm"),
        ipa_kokoro_en: None,
        text_kokoro: None,
        text_pocket: Some("Ferrum"),
        text_general: Some("Ferrum"),
    },
    en("NVIDIA", Some("ˈɛnviːdiɑː"), None, Some("Envidia")),
    en("Gigabyte", Some("ɡˈiːɡabaɪt"), None, Some("Gigabait")),
    en("Gigabytes", Some("ɡˈiːɡabaɪts"), None, Some("Gigabaits")),
    en("Gigabit", Some("ɡˈɪɡəbɪt"), None, Some("Gigabitt")),
    en("Software", Some("sˈɒftweə"), None, None),
    en("Hardware", Some("hˈɑːdweə"), None, None),
    en("Download", Some("dˈaʊnloʊd"), None, None),
    en("Downloads", Some("dˈaʊnloʊdz"), None, None),
    en("Gateway", Some("ɡˈeɪtveɪ"), None, None),
    en("Gateways", Some("ɡˈeɪtveɪz"), None, None),
    en("Performance", Some("pəˈfɔːməns"), None, None),
    en("Streaming", Some("stɹˈiːmɪŋ"), None, Some("Strihming")),
    en("Worker", Some("wˈɜːkə"), None, Some("Wörker")),
    en("Workers", Some("wˈɜːkəz"), None, Some("Wörkers")),
    en("Server", Some("sˈɜːvə"), None, Some("Sörver")),
    en("Servers", Some("sˈɜːvəz"), None, Some("Sörvers")),
    en("Router", Some("ɹˈaʊtə"), None, Some("Rauter")),
    en("Thread", Some("θɹɛd"), None, Some("Thred")),
    en("Threads", Some("θɹɛdz"), None, Some("Threds")),
    en("Frame", Some("fɹeɪm"), None, Some("Freim")),
    en("Frames", Some("fɹeɪmz"), None, Some("Freims")),
    en("Token", Some("tˈəʊkən"), None, Some("Touken")),
    en("Tokens", Some("tˈəʊkənz"), None, Some("Toukens")),
    en("Cache", Some("kˈæʃ"), None, Some("Käsch")),
    en("Feature", Some("fˈiːtʃə"), None, Some("Fietscher")),
    en("Features", Some("fˈiːtʃəz"), None, Some("Fietschers")),
    en("Debug", Some("diːbˈʌɡ"), None, Some("Dibagg")),
    en("Build", Some("bˈɪld"), None, Some("Bild")),
    en("Builds", Some("bˈɪldz"), None, Some("Bilds")),
    en("Commit", Some("kˈɒmɪt"), None, Some("Kommit")),
    en("Commits", Some("kˈɒmɪts"), None, Some("Kommits")),
    en("Interface", Some("ˈɪntəfeɪs"), None, Some("Interfeis")),
    en("Browser", Some("bɹˈaʊzə"), None, Some("Brauser")),
    en("Firmware", Some("fˈɜːmwɛə"), None, Some("Förmwähr")),
    en("Backend", Some("bˈækɛnd"), None, Some("Bäckend")),
    en("Frontend", Some("fɹˈʌntɛnd"), None, Some("Fröntend")),
    en("Cloud", Some("klˈaʊd"), None, Some("Klaud")),
    en("Headset", Some("hˈɛdsɛt"), None, Some("Hedsedd")),
    en("Prompt", Some("pɹˈɒmpt"), None, Some("Prompt")),
    en("GitHub", Some("ɡˈɪthʌb"), None, Some("Git Hub")),
    en("Git", Some("ɡˈɪt"), None, Some("Gitt")),
    en("Refresh", Some("ɹɪfɹˈɛʃ"), None, Some("Riefräsch")),
    en("Cognitive Evolution", Some("kˈɒɡnɪtɪv ˌiːvəlˈuːʃən"), None, Some("Kognitive Evolution")),
    en("Qwen", Some("kwˈɛn"), None, Some("Kwen")),
    en("Ollama", Some("ɒlˈɑːmə"), None, Some("Ollama")),
    en("Windows", Some("wˈɪndoʊz"), None, Some("Windows")),
    en("GeForce", Some("ɡˈiːfɔːs"), None, Some("Gie Force")),
    // --- Acronyms: Kokoro gets controlled text spellings (espeak-de), Pocket
    // keeps the empirically used German letter spellings.
    // HF04 Pocket A/B: GPU / G P U / G-P-U / Gie Pie Ju / Dschi Pie Ju all
    // transcribed as "Gipu"; the original text has the lowest WER -> keep it.
    en("GPU", None, Some("G P U"), None),
    en("CPU", None, Some("C P U"), Some("C P U")),
    en("APU", None, Some("A P U"), Some("A P U")),
    en("NPU", None, Some("N P U"), Some("N P U")),
    en("VRAM", None, Some("Vau Ramm"), Some("Vau Ramm")),
    en("RAM", None, Some("Ramm"), Some("Ramm")),
    en("ROM", None, Some("Romm"), Some("Romm")),
    en("BIOS", None, Some("Bios"), Some("Bios")),
    en("SSD", None, Some("S S D"), Some("S S D")),
    en("HDD", None, Some("H D D"), Some("H D D")),
    en("NVMe", None, Some("N V Me"), Some("N V Me")),
    en("USB", None, Some("U S B"), Some("U S B")),
    en("API", None, Some("A P I"), Some("A P I")),
    en("KI", None, Some("K I"), Some("K I")),
    en("OS", None, Some("O S"), Some("O S")),
    en("DNS", None, Some("D D N S"), Some("D D N S")),
    en("IP", None, Some("I P"), Some("I P")),
    en("TTS", None, Some("T T S"), Some("T T S")),
    en("STT", None, Some("S T T"), Some("S T T")),
    en("RTX", None, Some("R T X"), Some("R T X")),
    en("GTX", None, Some("G T X"), Some("G T X")),
    en("RX", None, Some("R X"), Some("R X")),
    en("E05", None, Some("E null fünf"), Some("E null fünf")),
    // --- German words with context-dependent English pronunciation.
    BuiltinEntry {
        term: "Version",
        language: "de",
        ipa_kokoro: Some("vɛʁziˈoːn"),
        ipa_kokoro_en: Some("vˈɜːʃən"),
        text_kokoro: None,
        text_pocket: None,
        text_general: None,
    },
];

// ------------------------------------------------------------------- engine

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PronunciationSegment {
    #[serde(rename = "type")]
    pub kind: String, // "ipa" | "text"
    pub value: String,
    /// Original/fallback text for an IPA segment (used if the adapter must
    /// fall back to text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppliedPronunciation {
    pub term: String,
    pub matched: String,
    pub spoken_as: String,
    pub kind: String, // "ipa" | "text"
    pub source: String, // "builtin" | "dictionary" | "custom"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compound: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PronunciationPlan {
    pub original: String,
    pub engine: String,
    pub normalized: String,
    /// Engine-facing text. For Kokoro direct IPA segments are shown as
    /// `[ipa]`; for Pocket it is the substituted text.
    pub engine_text: String,
    /// Plain text fallback (also `TtsRequest.text`) without IPA brackets.
    pub fallback_text: String,
    /// Kokoro segment list (IPA + cleaned text). Empty for text-only engines.
    pub segments: Vec<PronunciationSegment>,
    /// Human-readable list of applied IPA terms, e.g. `Updates → ˈʌpdeɪts`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipa: Option<String>,
    pub context_language: String,
    pub markers_removed: usize,
    pub applied: Vec<AppliedPronunciation>,
    pub warnings: Vec<String>,
}

pub fn normalize_engine_key(engine: &str) -> String {
    match engine.trim().to_lowercase().as_str() {
        "kokoro" | "kokoro_onnx" | "kokoro-onnx" | "victoria" | "kokoro_victoria" => "kokoro".to_string(),
        "pocket" | "pocket6" | "pocket6l" | "pocket-tts" | "pocket_tts" | "pocket_juergen" | "pocket_bill" | "pocket_anna" => "pocket".to_string(),
        "piper" => "piper".to_string(),
        "" | "general" | "auto" => "general".to_string(),
        other => other.to_string(),
    }
}

pub fn profile_engine(profile_id: &str) -> &'static str {
    match profile_id.trim() {
        "kokoro_victoria" => "kokoro",
        "pocket_juergen" | "pocket_bill" | "pocket_anna" => "pocket",
        "thorsten" | "kerstin" | "thorsten_fun" => "piper",
        "jonas" | "lena" => "canora",
        "qwen_ryan" | "qwen_aiden" => "qwen3",
        _ => "general",
    }
}

pub fn default_voice_profile() -> &'static str {
    "kokoro_victoria"
}

fn strip_code_switch_markers(input: &str) -> (String, usize) {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut removed = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '(' && i + 3 < chars.len() && chars[i + 3] == ')' {
            let lang: String = chars[i + 1..i + 3].iter().collect::<String>().to_lowercase();
            // Only real Kokoro code-switch markers are removed. Ordinary
            // parenthetical words such as "(TV)" must stay untouched.
            if lang == "en" || lang == "de" {
                removed += 1;
                i += 4;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    (out, removed)
}

fn collapse_spaces(s: &str) -> String {
    // Keep punctuation spacing close to the legacy normalizer.
    let mut out = s.to_string();
    for (from, to) in [("  ", " "), (" .", "."), (" ,", ","), (" ;", ";"), (" :", ":"), (" !", "!"), (" ?", "?")] {
        while out.contains(from) {
            out = out.replace(from, to);
        }
    }
    out.trim().to_string()
}

/// Same screen-to-spoken preprocessing as the legacy `tts_speakable_for`.
fn prepare_screen_text(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut no_brackets = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            let mut j = i + 1;
            let mut label = String::new();
            while j < chars.len() && chars[j] != ']' {
                label.push(chars[j]);
                j += 1;
            }
            if j < chars.len() && j + 1 < chars.len() && chars[j + 1] == '(' {
                let mut k = j + 2;
                let mut url = String::new();
                while k < chars.len() && chars[k] != ')' {
                    url.push(chars[k]);
                    k += 1;
                }
                let is_link = url.starts_with("http://") || url.starts_with("https://") || url.starts_with("www.");
                if k < chars.len() && is_link {
                    no_brackets.push_str(&label);
                    i = k + 1;
                    continue;
                }
            }
            if j < chars.len() {
                i = j + 1;
                continue;
            }
        }
        no_brackets.push(chars[i]);
        i += 1;
    }
    let mut out = no_brackets
        .replace("**", "")
        .replace('`', "")
        .replace("profil.name", "Name")
        .replace("profil.interessen", "Interessen")
        .replace("stil.sprache", "Sprache")
        .replace("stil.ton", "Ton")
        .replace(" · ", ", ")
        .replace('·', ",");
    for (from, to) in [("  ", " "), (" .", "."), (" ,", ","), (" ;", ";"), (" :", ":")] {
        while out.contains(from) {
            out = out.replace(from, to);
        }
    }
    out
}

fn detect_sentence_language(text: &str) -> &'static str {
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let de_stop = [
        "der", "die", "das", "und", "ist", "sind", "mit", "für", "fuer", "auf", "den", "dem", "ein",
        "eine", "nicht", "läuft", "laeuft", "prüft", "prueft", "bei", "von", "im", "zu", "hat", "werden",
        "wird", "bitte", "gerade", "heute", "noch", "alle", "wir", "ich", "du", "es", "sie", "er", "oder",
    ];
    let en_stop = [
        "the", "and", "is", "are", "with", "for", "this", "that", "of", "to", "in", "it", "on", "at",
        "from", "by", "be", "was", "were", "has", "have", "we", "you", "they", "or", "not", "all",
        "now", "today", "running", "check",
    ];
    let mut de_score = 0i32;
    let mut en_score = 0i32;
    if text.contains('ß') || text.contains('ä') || text.contains('ö') || text.contains('ü') {
        de_score += 2;
    }
    for w in words {
        if de_stop.contains(&w) {
            de_score += 1;
        }
        if en_stop.contains(&w) {
            en_score += 1;
        }
    }
    if de_score == 0 && en_score == 0 {
        return "de";
    }
    if en_score >= de_score * 2 && en_score > 0 {
        return "en";
    }
    if de_score >= en_score * 2 && de_score > 0 {
        return "de";
    }
    "mixed"
}

#[derive(Clone)]
struct Entry {
    term: String,
    words: usize,
    ipa_kokoro: Option<String>,
    ipa_kokoro_en: Option<String>,
    text_kokoro: Option<String>,
    text_pocket: Option<String>,
    text_general: Option<String>,
    source: String,
}

pub fn pluralize_word(term: &str) -> Option<String> {
    if term.contains(' ') || term.contains('-') {
        return None;
    }
    let lower = term.to_lowercase();
    if lower.is_empty() || !lower.chars().all(|c| c.is_alphabetic()) {
        return None;
    }
    if lower.ends_with('s') || lower.ends_with('x') || lower.ends_with('z')
        || lower.ends_with("ch") || lower.ends_with("sh")
    {
        return Some(format!("{term}es"));
    }
    if lower.ends_with('y')
        && lower.len() > 1
        && !matches!(lower.as_bytes()[lower.len() - 2], b'a' | b'e' | b'i' | b'o' | b'u')
    {
        return Some(format!("{}ies", &term[..term.len() - 1]));
    }
    Some(format!("{term}s"))
}

fn plural_ipa(ipa: &str) -> String {
    let trimmed = ipa.trim_end();
    let last = trimmed.chars().last().unwrap_or(' ');
    let voiced_extra = matches!(
        last,
        'a' | 'ɑ' | 'ɐ' | 'ɒ' | 'æ' | 'ɔ' | 'ə' | 'ɚ' | 'ɛ' | 'ɜ' | 'e' | 'i' | 'ɪ' | 'o' | 'ʊ' | 'u' | 'ʌ'
            | 'ɹ' | 'l' | 'm' | 'n' | 'ŋ' | 'b' | 'd' | 'ɡ' | 'v' | 'ð' | 'z' | 'ʒ'
    );
    let sibilant = matches!(last, 's' | 'z' | 'ʃ' | 'ʒ');
    if sibilant {
        format!("{trimmed}ɪz")
    } else if voiced_extra {
        format!("{trimmed}z")
    } else {
        format!("{trimmed}s")
    }
}

fn build_entries(engine: &str, dict: &PronDictionary, custom: &[CustomPronunciationEntry]) -> Vec<Entry> {
    let mut map: BTreeMap<String, Entry> = BTreeMap::new();
    for b in BUILTIN_VOCABULARY {
        let key = b.term.to_lowercase();
        map.insert(
            key,
            Entry {
                term: b.term.to_string(),
                words: b.term.split_whitespace().count(),
                ipa_kokoro: b.ipa_kokoro.map(|s| s.to_string()),
                ipa_kokoro_en: b.ipa_kokoro_en.map(|s| s.to_string()),
                text_kokoro: b.text_kokoro.map(|s| s.to_string()),
                text_pocket: b.text_pocket.map(|s| s.to_string()),
                text_general: b.text_general.map(|s| s.to_string()),
                source: "builtin".to_string(),
            },
        );
    }
    // Existing speech-dictionary.json overrides stay effective as text
    // variants. General entries fill gaps only (structured built-ins win), and
    // engine-specific entries override them.
    if matches!(engine, "kokoro" | "pocket") {
        for (term, value) in &dict.general {
            let key = term.to_lowercase();
            if map.contains_key(&key) {
                continue;
            }
            map.insert(
                key,
                Entry {
                    term: term.clone(),
                    words: term.split_whitespace().count(),
                    ipa_kokoro: None,
                    ipa_kokoro_en: None,
                    text_kokoro: if engine == "kokoro" { Some(value.clone()) } else { None },
                    text_pocket: if engine == "pocket" { Some(value.clone()) } else { None },
                    text_general: None,
                    source: "dictionary".to_string(),
                },
            );
        }
    }
    let specific = match engine {
        "kokoro" => dict.engines.get("kokoro"),
        "pocket" => dict.engines.get("pocket"),
        "piper" => dict.engines.get("piper"),
        _ => None,
    };
    if let Some(specific) = specific {
        for (term, value) in specific {
            let key = term.to_lowercase();
            let e = map.entry(key).or_insert_with(|| Entry {
                term: term.clone(),
                words: term.split_whitespace().count(),
                ipa_kokoro: None,
                ipa_kokoro_en: None,
                text_kokoro: None,
                text_pocket: None,
                text_general: None,
                source: "dictionary".to_string(),
            });
            match engine {
                "kokoro" => {
                    e.text_kokoro = Some(value.clone());
                    // An explicit file override wins over built-in IPA.
                    e.ipa_kokoro = None;
                    e.ipa_kokoro_en = None;
                }
                "pocket" => e.text_pocket = Some(value.clone()),
                "piper" => e.text_general = Some(value.clone()),
                _ => {}
            }
            e.source = "dictionary".to_string();
        }
    }
    // User dictionary from settings has the highest priority.
    for c in custom {
        if !c.enabled {
            continue;
        }
        let cleaned = c.clone().cleaned();
        let key = cleaned.term.to_lowercase();
        let e = map.entry(key).or_insert_with(|| Entry {
            term: cleaned.term.clone(),
            words: cleaned.term.split_whitespace().count(),
            ipa_kokoro: None,
            ipa_kokoro_en: None,
            text_kokoro: None,
            text_pocket: None,
            text_general: None,
            source: "custom".to_string(),
        });
        e.term = cleaned.term.clone();
        e.words = cleaned.term.split_whitespace().count();
        e.ipa_kokoro = cleaned.ipa_kokoro.clone();
        e.ipa_kokoro_en = None;
        e.text_kokoro = cleaned.text_kokoro.clone();
        e.text_pocket = cleaned.text_pocket.clone();
        e.text_general = cleaned.text_general.clone();
        e.source = "custom".to_string();
    }
    let mut entries: Vec<Entry> = map.into_values().collect();
    entries.sort_by(|a, b| {
        b.words
            .cmp(&a.words)
            .then(b.term.chars().count().cmp(&a.term.chars().count()))
            .then(a.term.to_lowercase().cmp(&b.term.to_lowercase()))
    });
    entries
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn char_at(s: &str, idx: usize) -> Option<char> {
    s.get(idx..).and_then(|rest| rest.chars().next())
}

fn word_end(s: &str, mut idx: usize) -> usize {
    while let Some(c) = char_at(s, idx) {
        if !is_word_char(c) {
            break;
        }
        idx += c.len_utf8();
    }
    idx
}

#[cfg(test)]
mod acronym_case_tests {
    use super::match_term_at;

    #[test]
    fn city_of_rome_is_not_read_only_memory() {
        assert!(match_term_at("Rom ist schön", 0, "ROM").is_none());
        assert!(match_term_at("ROM ist Speicher", 0, "ROM").is_some());
        assert!(match_term_at("ram voll", 0, "RAM").is_some());
        for engine in ["general", "qwen", "pocket", "kokoro"] {
            let spoken = crate::speech_intel::normalize_spoken("Die Hauptstadt ist Rom.", engine, &Default::default());
            assert!(spoken.contains("Rom."), "{engine}: {spoken}");
        }
    }
}

fn eq_ci(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Try to match `term` (or its plural form) starting at byte `start`.
/// Multi-word terms allow any whitespace between words. Returns
/// `(end_byte, plural_used)`.
fn match_term_at(text: &str, start: usize, term: &str) -> Option<(usize, bool)> {
    let term_words: Vec<&str> = term.split_whitespace().collect();
    if term_words.is_empty() {
        return None;
    }
    // "ROM" is read-only memory, "Rom" is the city: this acronym needs its exact spelling.
    if term == "ROM" && !text[start..].starts_with(term) {
        return None;
    }
    let mut pos = start;
    let mut matched_plural = false;
    for (wi, tw) in term_words.iter().enumerate() {
        let we = word_end(text, pos);
        if we == pos {
            return None;
        }
        let word = &text[pos..we];
        let is_last = wi + 1 == term_words.len();
        if !eq_ci(word, tw) {
            if is_last {
                if let Some(pl) = pluralize_word(tw) {
                    if eq_ci(word, &pl) {
                        matched_plural = true;
                    } else {
                        return None;
                    }
                } else {
                    return None;
                }
            } else {
                return None;
            }
        }
        pos = we;
        if !is_last {
            let mut sep = pos;
            while let Some(c) = char_at(text, sep) {
                if c.is_whitespace() {
                    sep += c.len_utf8();
                } else {
                    break;
                }
            }
            if sep == pos {
                return None;
            }
            pos = sep;
        }
    }
    // Word boundary after the phrase. A hyphen is a valid boundary so
    // `GPU-Temperatur` and `Software-Update` match their parts.
    if let Some(c) = char_at(text, pos) {
        if is_word_char(c) {
            return None;
        }
    }
    Some((pos, term_words.len() == 1 && matched_plural))
}

fn choose_kokoro_variant(
    entry: &Entry,
    sentence_lang: &str,
    plural: bool,
) -> Option<(String, String)> {
    // returns (kind, value)
    let ipa_candidate = if sentence_lang == "en" {
        entry
            .ipa_kokoro_en
            .as_deref()
            .or(entry.ipa_kokoro.as_deref())
    } else {
        entry.ipa_kokoro.as_deref()
    };
    if let Some(ipa) = ipa_candidate {
        let ipa_value = if plural && entry.words == 1 {
            plural_ipa(ipa)
        } else {
            ipa.to_string()
        };
        if is_kokoro_ipa_supported(&ipa_value) {
            return Some(("ipa".to_string(), ipa_value));
        }
    }
    if let Some(text) = &entry.text_kokoro {
        let value = if plural && entry.words == 1 {
            pluralize_word(text).unwrap_or_else(|| text.clone())
        } else {
            text.clone()
        };
        return Some(("text".to_string(), value));
    }
    None
}

fn choose_pocket_variant(entry: &Entry, plural: bool) -> Option<String> {
    let base = entry
        .text_pocket
        .as_deref()
        .or(entry.text_general.as_deref())?;
    if plural && entry.words == 1 {
        let value = format!("{base}s");
        Some(value)
    } else {
        Some(base.to_string())
    }
}

struct Builder {
    engine: String,
    sentence_lang: String,
    engine_text: String,
    fallback_text: String,
    segments: Vec<PronunciationSegment>,
    applied: Vec<AppliedPronunciation>,
    ipa_parts: Vec<String>,
    warnings: Vec<String>,
}

impl Builder {
    fn new(engine: &str, sentence_lang: &str) -> Self {
        Self {
            engine: engine.to_string(),
            sentence_lang: sentence_lang.to_string(),
            engine_text: String::new(),
            fallback_text: String::new(),
            segments: Vec::new(),
            applied: Vec::new(),
            ipa_parts: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn push_text(&mut self, value: &str) {
        if value.is_empty() {
            return;
        }
        self.engine_text.push_str(value);
        self.fallback_text.push_str(value);
        if self.engine == "kokoro" {
            if let Some(last) = self.segments.last_mut() {
                if last.kind == "text" {
                    last.value.push_str(value);
                    return;
                }
            }
            self.segments.push(PronunciationSegment {
                kind: "text".to_string(),
                value: value.to_string(),
                text: None,
            });
        }
    }

    fn push_match(
        &mut self,
        entry: &Entry,
        matched: &str,
        plural: bool,
        compound: Option<String>,
    ) {
        match self.engine.as_str() {
            "kokoro" => {
                match choose_kokoro_variant(entry, &self.sentence_lang, plural) {
                    Some((kind, value)) if kind == "ipa" => {
                        self.engine_text.push_str(&format!("[{value}]"));
                        self.fallback_text.push_str(matched);
                        self.segments.push(PronunciationSegment {
                            kind: "ipa".to_string(),
                            value: value.clone(),
                            text: Some(matched.to_string()),
                        });
                        self.ipa_parts.push(format!("{} → {}", matched, value));
                        self.applied.push(AppliedPronunciation {
                            term: entry.term.clone(),
                            matched: matched.to_string(),
                            spoken_as: value,
                            kind: "ipa".to_string(),
                            source: entry.source.clone(),
                            compound,
                        });
                    }
                    Some((_kind, value)) => {
                        self.push_text(&value);
                        self.applied.push(AppliedPronunciation {
                            term: entry.term.clone(),
                            matched: matched.to_string(),
                            spoken_as: value,
                            kind: "text".to_string(),
                            source: entry.source.clone(),
                            compound,
                        });
                    }
                    None => {
                        // No reliable variant: clean original text (markers were
                        // already stripped before matching).
                        self.push_text(matched);
                        self.applied.push(AppliedPronunciation {
                            term: entry.term.clone(),
                            matched: matched.to_string(),
                            spoken_as: matched.to_string(),
                            kind: "text".to_string(),
                            source: entry.source.clone(),
                            compound,
                        });
                    }
                }
            }
            "pocket" => match choose_pocket_variant(entry, plural) {
                Some(value) => {
                    self.push_text(&value);
                    self.applied.push(AppliedPronunciation {
                        term: entry.term.clone(),
                        matched: matched.to_string(),
                        spoken_as: value,
                        kind: "text".to_string(),
                        source: entry.source.clone(),
                        compound,
                    });
                }
                None => {
                    self.push_text(matched);
                    if entry.source == "custom" || entry.source == "dictionary" {
                        // Explicit entry without pocket variant: keep original.
                    }
                }
            },
            _ => self.push_text(matched),
        }
    }
}

fn ci_starts_with(haystack: &str, needle: &str) -> bool {
    if haystack.len() < needle.len() {
        return false;
    }
    haystack
        .get(..needle.len())
        .map(|p| p.to_lowercase() == needle.to_lowercase())
        .unwrap_or(false)
}

fn ci_ends_with(haystack: &str, needle: &str) -> bool {
    if haystack.len() < needle.len() {
        return false;
    }
    haystack
        .get(haystack.len() - needle.len()..)
        .map(|p| p.to_lowercase() == needle.to_lowercase())
        .unwrap_or(false)
}

fn match_compound_prefix(
    token: &str,
    entries: &[Entry],
    engine: &str,
) -> Option<(Entry, String)> {
    for e in entries {
        if e.words != 1 || e.term.chars().count() < 4 {
            continue;
        }
        if !ci_starts_with(token, &e.term) {
            continue;
        }
        let rem = &token[e.term.len()..];
        if rem.chars().count() < 3 || !rem.chars().all(|c| c.is_alphabetic()) {
            continue;
        }
        let has_variant = match engine {
            "kokoro" => e.ipa_kokoro.is_some() || e.text_kokoro.is_some(),
            "pocket" => e.text_pocket.is_some() || e.text_general.is_some(),
            _ => false,
        };
        if !has_variant {
            continue;
        }
        return Some((e.clone(), rem.to_string()));
    }
    None
}

fn match_compound_suffix(
    token: &str,
    entries: &[Entry],
    engine: &str,
) -> Option<(String, Entry)> {
    for e in entries {
        if e.words != 1 || e.term.chars().count() < 4 {
            continue;
        }
        if !ci_ends_with(token, &e.term) {
            continue;
        }
        let cut = token.len() - e.term.len();
        let rem = &token[..cut];
        if rem.chars().count() < 3 || !rem.chars().all(|c| c.is_alphabetic()) {
            continue;
        }
        // Avoid splitting ordinary English plurals/words in the middle.
        let has_variant = match engine {
            "kokoro" => e.ipa_kokoro.is_some() || e.text_kokoro.is_some(),
            "pocket" => e.text_pocket.is_some() || e.text_general.is_some(),
            _ => false,
        };
        if !has_variant {
            continue;
        }
        return Some((rem.to_string(), e.clone()));
    }
    None
}

fn scan_with_vocabulary(
    base: &str,
    engine: &str,
    sentence_lang: &str,
    entries: &[Entry],
) -> Builder {
    let mut b = Builder::new(engine, sentence_lang);
    let mut i = 0usize;
    while i < base.len() {
        let c = match char_at(base, i) {
            Some(c) => c,
            None => break,
        };
        if is_word_char(c) {
            let token_end = word_end(base, i);
            let token = &base[i..token_end];
            let mut matched_entry: Option<(usize, bool, Entry)> = None;
            for e in entries {
                if let Some((end, plural)) = match_term_at(base, i, &e.term) {
                    matched_entry = Some((end, plural, e.clone()));
                    break;
                }
            }
            if let Some((end, plural, entry)) = matched_entry {
                let matched = &base[i..end];
                b.push_match(&entry, matched, plural, None);
                i = end;
                continue;
            }
            // Closed German compounds: prefix ("Softwareproblem") or suffix
            // ("Systemupdate"). Hyphenated compounds are already split by the
            // word-boundary scanner.
            if token.chars().count() >= 6 && (i == 0 || !is_word_char(char_at(base, i - 1).unwrap_or(' '))) {
                if let Some((entry, rem)) = match_compound_prefix(token, entries, engine) {
                    b.push_match(&entry, &entry.term, false, Some(token.to_string()));
                    b.push_text(&rem);
                    i = token_end;
                    continue;
                }
                if let Some((rem, entry)) = match_compound_suffix(token, entries, engine) {
                    b.push_text(&rem);
                    b.push_match(&entry, &entry.term, false, Some(token.to_string()));
                    i = token_end;
                    continue;
                }
            }
            b.push_text(token);
            i = token_end;
            continue;
        }
        // Non-word character: append as text.
        let mut buf = [0u8; 4];
        b.push_text(c.encode_utf8(&mut buf));
        i += c.len_utf8();
    }
    b
}

fn finish_plan(
    original: &str,
    engine_key: &str,
    normalized: &str,
    markers_removed: usize,
    b: Builder,
    warnings: Vec<String>,
) -> PronunciationPlan {
    let engine_text = collapse_spaces(&b.engine_text);
    let fallback_text = collapse_spaces(&b.fallback_text);
    let ipa = if b.ipa_parts.is_empty() {
        None
    } else {
        Some(b.ipa_parts.join(" · "))
    };
    PronunciationPlan {
        original: original.to_string(),
        engine: engine_key.to_string(),
        normalized: normalized.to_string(),
        engine_text,
        fallback_text,
        segments: b.segments,
        ipa,
        context_language: b.sentence_lang,
        markers_removed,
        applied: b.applied,
        warnings,
    }
}

/// Plan the spoken form for a screen sentence. Never mutates screen text.
pub fn plan(
    text: &str,
    engine: &str,
    dict: &PronDictionary,
    custom: &[CustomPronunciationEntry],
) -> PronunciationPlan {
    let engine_key = normalize_engine_key(engine);
    let prepared = prepare_screen_text(text);
    let base_empty = PronDictionary::default();
    let base_raw = speech_intel::normalize_spoken(&prepared, "general", &base_empty);
    let (base_clean, base_markers) = strip_code_switch_markers(&base_raw);
    let normalized = collapse_spaces(&base_clean);

    // General/Piper keep the HF03 normalizer and dictionary exactly as before.
    if !matches!(engine_key.as_str(), "kokoro" | "pocket") {
        let legacy_raw = speech_intel::normalize_spoken(&prepared, &engine_key, dict);
        let (legacy_clean, legacy_markers) = strip_code_switch_markers(&legacy_raw);
        let mut legacy = collapse_spaces(&legacy_clean);
        legacy = legacy
            .trim_end_matches([',', ';', ':', ' '])
            .trim()
            .to_string();
        if legacy.chars().all(|c| !c.is_alphanumeric()) {
            legacy.clear();
        }
        let segments = if legacy.is_empty() {
            Vec::new()
        } else {
            vec![PronunciationSegment {
                kind: "text".to_string(),
                value: legacy.clone(),
                text: None,
            }]
        };
        return PronunciationPlan {
            original: text.to_string(),
            engine: engine_key,
            normalized,
            engine_text: legacy.clone(),
            fallback_text: legacy,
            segments,
            ipa: None,
            context_language: detect_sentence_language(&base_clean).to_string(),
            markers_removed: base_markers + legacy_markers,
            applied: Vec::new(),
            warnings: Vec::new(),
        };
    }

    let sentence_lang = detect_sentence_language(&base_clean);
    let entries = build_entries(&engine_key, dict, custom);
    let mut b = scan_with_vocabulary(&base_clean, &engine_key, sentence_lang, &entries);
    let mut warnings = Vec::new();
    // Validate every direct IPA segment before it reaches the adapter; if a
    // custom/built-in IPA ever leaves the model vocabulary, fall back to text.
    if engine_key == "kokoro" {
        let mut fixed: Vec<PronunciationSegment> = Vec::new();
        for mut seg in b.segments.drain(..) {
            if seg.kind == "ipa" && !is_kokoro_ipa_supported(&seg.value) {
                warnings.push(format!(
                    "IPA '{}' nicht im Kokoro-Vokabular -> Text-Fallback",
                    seg.value
                ));
                let fallback = seg.text.clone().unwrap_or_else(|| seg.value.clone());
                seg.kind = "text".to_string();
                seg.value = fallback;
                seg.text = None;
            }
            if let Some(last) = fixed.last_mut() {
                if last.kind == "text" && seg.kind == "text" {
                    last.value.push_str(&seg.value);
                    continue;
                }
            }
            fixed.push(seg);
        }
        b.segments = fixed;
    }
    b.warnings.extend(warnings.clone());
    let mut plan = finish_plan(
        text,
        &engine_key,
        &normalized,
        base_markers,
        b,
        warnings,
    );
    plan.engine_text = plan
        .engine_text
        .trim_end_matches([',', ';', ':', ' '])
        .trim()
        .to_string();
    plan.fallback_text = plan
        .fallback_text
        .trim_end_matches([',', ';', ':', ' '])
        .trim()
        .to_string();
    if plan.engine_text.chars().all(|c| !c.is_alphanumeric()) {
        plan.engine_text.clear();
        plan.fallback_text.clear();
        plan.segments.clear();
    }
    plan
}

// ------------------------------------------------- correction candidate API

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CorrectionDraft {
    pub term: Option<String>,
    pub ipa_kokoro: Option<String>,
    pub text_kokoro: Option<String>,
    pub text_pocket: Option<String>,
    pub text_general: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorrectionCandidate {
    #[serde(rename = "type")]
    pub kind: String,
    pub detected: bool,
    pub utterance: String,
    pub term: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_entry: Option<CustomPronunciationEntry>,
    pub requires_confirmation: bool,
    pub applied: bool,
    pub note: String,
}

/// Deterministic, explicit-only preparation for later spoken corrections
/// ("Jarvis, sprich dieses Wort anders aus."). It never changes the dictionary
/// and never calls the LLM.
pub fn correction_candidate(utterance: &str, draft: Option<CorrectionDraft>) -> CorrectionCandidate {
    let lower = utterance.to_lowercase();
    let trigger = lower.contains("sprich")
        && (lower.contains("anders aus") || lower.contains("anders aussprechen"));
    let draft = draft.unwrap_or_default();
    let mut term = draft.term.clone().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if term.is_none() {
        // Quoted word/phrase first.
        for (open, close) in [('„', '“'), ('"', '"'), ('“', '”'), ('\'', '\''), ('»', '«')] {
            if let (Some(a), Some(b)) = (utterance.find(open), utterance.rfind(close)) {
                if b > a + open.len_utf8() {
                    let candidate = utterance[a + open.len_utf8()..b].trim().to_string();
                    if !candidate.is_empty() && candidate.chars().count() <= 64 {
                        term = Some(candidate);
                        break;
                    }
                }
            }
        }
    }
    if term.is_none() {
        if let Some(pos) = lower.find("sprich ") {
            let rest = &utterance[pos + "sprich ".len()..];
            let rest_lower = rest.to_lowercase();
            let end = rest_lower.find(" anders aus").or_else(|| rest_lower.find(" anders")).unwrap_or(rest.len());
            let candidate = rest[..end]
                .trim()
                .trim_matches(|c: char| c == '.' || c == ',' || c == '!' || c == '?' || c == '"' || c == '„' || c == '“')
                .to_string();
            if !candidate.is_empty() && candidate.chars().count() <= 64 && candidate.split_whitespace().count() <= 6 {
                term = Some(candidate);
            }
        }
    }
    let mut suggested = None;
    let mut validation_note = String::new();
    if let Some(t) = &term {
        let entry = CustomPronunciationEntry {
            term: t.clone(),
            ipa_kokoro: draft.ipa_kokoro,
            text_kokoro: draft.text_kokoro,
            text_pocket: draft.text_pocket,
            text_general: draft.text_general,
            enabled: true,
        }
        .cleaned();
        if entry.has_variant() {
            match validate_entry(&entry) {
                Ok(valid) => suggested = Some(valid),
                Err(err) => validation_note = format!(" Ungueltige Variante: {err}."),
            }
        }
    }
    let note = if !trigger && !utterance.trim().is_empty() {
        "Kein Korrektur-Ausloeser erkannt (erwartet z. B. 'Jarvis, sprich dieses Wort anders aus.'). Es wurde nichts geaendert.".to_string()
    } else if term.is_none() {
        "Korrektur-Ausloeser erkannt, aber kein Begriff extrahiert. Es wurde nichts geaendert.".to_string()
    } else if suggested.is_none() {
        format!(
            "Kandidat erkannt. Es fehlt noch eine gepruefte Variante (ipa_kokoro/text_pocket/text_kokoro). Es wurde nichts geaendert.{validation_note}"
        )
    } else {
        "Kandidat vorbereitet. Das Woerterbuch wird erst nach expliziter Bestaetigung (confirm=true) geaendert.".to_string()
    };
    CorrectionCandidate {
        kind: "pronunciation_correction_candidate".to_string(),
        detected: trigger && term.is_some(),
        utterance: utterance.to_string(),
        term,
        suggested_entry: suggested,
        requires_confirmation: true,
        applied: false,
        note,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custom(term: &str, ipa: Option<&str>, pocket: Option<&str>) -> CustomPronunciationEntry {
        CustomPronunciationEntry {
            term: term.to_string(),
            ipa_kokoro: ipa.map(|s| s.to_string()),
            text_pocket: pocket.map(|s| s.to_string()),
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn kokoro_uses_direct_ipa_and_keeps_other_text_clean() {
        let dict = PronDictionary::builtin();
        let p = plan(
            "Die Updates für Computer, Software und Hardware laufen stabil.",
            "kokoro",
            &dict,
            &[],
        );
        assert_eq!(p.context_language, "de");
        assert!(p.engine_text.contains("[ˈʌpdeɪts]"));
        assert!(p.engine_text.contains("[kɔmpjˈuːtɜ]"));
        assert!(p.engine_text.contains("[sˈɒftweə]"));
        assert!(p.engine_text.contains("[hˈɑːdweə]"));
        assert!(!p.fallback_text.contains('['));
        assert!(p.segments.iter().any(|s| s.kind == "ipa" && s.value == "ˈʌpdeɪts"));
        assert!(p.ipa.as_deref().unwrap_or("").contains("Updates → ˈʌpdeɪts"));
        assert!(!p.engine_text.contains("Apdeits"));
    }

    #[test]
    fn pocket_uses_own_text_variants_without_kokoro_ipa() {
        let dict = PronDictionary::builtin();
        let p = plan("Die Updates für Computer und Gigabyte.", "pocket", &dict, &[]);
        assert!(p.ipa.is_none());
        assert!(p.segments.is_empty() || p.segments.iter().all(|s| s.kind == "text"));
        assert!(p.engine_text.contains("Apdeits"));
        assert!(p.engine_text.contains("Komputer"));
        assert!(p.engine_text.contains("Gigabait"));
        assert!(!p.engine_text.contains("ˈ"));
    }

    #[test]
    fn plurals_case_and_compounds_are_handled() {
        let dict = PronDictionary::builtin();
        let p = plan("Die Updates, Gateways, Downloads und Gigabytes laufen.", "kokoro", &dict, &[]);
        assert!(p.engine_text.contains("[ˈʌpdeɪts]"));
        assert!(p.engine_text.contains("[ɡˈeɪtveɪz]"));
        assert!(p.engine_text.contains("[dˈaʊnloʊdz]"));
        assert!(p.engine_text.contains("[ɡˈiːɡabaɪts]"));
        let p2 = plan("Die GPU-Temperatur und das Software-Update.", "kokoro", &dict, &[]);
        assert!(p2.engine_text.contains("G P U-Temperatur"));
        assert!(p2.engine_text.contains("[sˈɒftweə]-[ˈʌpdeɪt]"));
        let p3 = plan("Ein Softwareproblem und ein Systemupdate.", "kokoro", &dict, &[]);
        assert!(p3.engine_text.contains("[sˈɒftweə]problem"));
        assert!(p3.engine_text.contains("System[ˈʌpdeɪt]"));
        let p4 = plan("die updates laufen", "pocket", &dict, &[]);
        assert!(p4.engine_text.contains("Apdeits"));
    }

    #[test]
    fn context_language_switches_german_and_english_pronunciation() {
        let dict = PronDictionary::builtin();
        let de = plan("Die Version ist neu.", "kokoro", &dict, &[]);
        assert_eq!(de.context_language, "de");
        assert!(de.engine_text.contains("[vɛʁziˈoːn]"));
        let en = plan("The version is new.", "kokoro", &dict, &[]);
        assert_eq!(en.context_language, "en");
        assert!(en.engine_text.contains("[vˈɜːʃən]"));
    }

    #[test]
    fn markers_are_removed_and_never_sent_to_engine() {
        let dict = PronDictionary::builtin();
        let p = plan("Die (en)Updates(de) sind da.", "kokoro", &dict, &[]);
        assert_eq!(p.markers_removed, 2);
        assert!(!p.engine_text.contains("(en)"));
        assert!(!p.engine_text.contains("(de)"));
        assert!(!p.fallback_text.contains("(en)"));
    }

    #[test]
    fn custom_entries_override_variants_and_validate() {
        let dict = PronDictionary::builtin();
        let entries = vec![custom("Jarvis", Some("dʒˈɑːvɪs"), Some("Dschawis"))];
        let k = plan("Jarvis ist da.", "kokoro", &dict, &entries);
        assert!(k.engine_text.contains("[dʒˈɑːvɪs]"));
        let p = plan("Jarvis ist da.", "pocket", &dict, &entries);
        assert!(p.engine_text.contains("Dschawis"));
        let bad = custom("X", Some("ABC(de)"), None);
        assert!(validate_entry(&bad).is_err());
        assert!(validate_entry(&custom("Computer", Some("kɔmpjˈuːtɜ"), None)).is_ok());
        let duplicate = vec![custom("Foo", Some("fuː"), None), custom("foo", Some("fuː"), None)];
        assert!(validate_custom_entries(&duplicate).is_err());
    }

    #[test]
    fn invalid_ipa_falls_back_to_text() {
        let dict = PronDictionary::builtin();
        // Manually bypass validation via a custom entry that is then built:
        // the planner must still guard direct IPA.
        let entries = vec![CustomPronunciationEntry {
            term: "Testwort".to_string(),
            ipa_kokoro: Some("ʏ".to_string()),
            text_kokoro: Some("Testwort".to_string()),
            ..Default::default()
        }];
        let p = plan("Testwort", "kokoro", &dict, &entries);
        assert!(p.engine_text.contains("Testwort"));
        assert!(p.ipa.is_none());
    }

    #[test]
    fn non_code_switch_parentheses_are_preserved() {
        let dict = PronDictionary::builtin();
        let p = plan("Die (TV) Show läuft.", "kokoro", &dict, &[]);
        assert_eq!(p.markers_removed, 0);
        assert!(p.engine_text.contains("(TV)"), "parenthese erhalten: {}", p.engine_text);
        assert!(p.fallback_text.contains("(TV)"));
        let p2 = plan("Die (en)Updates(de) sind da.", "kokoro", &dict, &[]);
        assert_eq!(p2.markers_removed, 2);
        assert!(!p2.engine_text.contains("(en)"));
        assert!(!p2.engine_text.contains("(de)"));
    }

    #[test]
    fn legacy_general_dictionary_entries_remain_available() {
        let dict = PronDictionary::builtin();
        let k = plan("Git ist ein Werkzeug.", "kokoro", &dict, &[]);
        assert!(k.engine_text.contains("[ɡˈɪt]"), "Kokoro Git IPA: {}", k.engine_text);
        let p = plan("Git ist ein Werkzeug.", "pocket", &dict, &[]);
        assert!(p.engine_text.contains("Gitt"), "Pocket Git: {}", p.engine_text);
    }

    #[test]
    fn correction_candidate_is_explicit_only() {
        let c = correction_candidate(
            "Jarvis, sprich dieses Wort anders aus.",
            Some(CorrectionDraft {
                term: Some("Updates".to_string()),
                ipa_kokoro: Some("ˈʌpdeɪts".to_string()),
                ..Default::default()
            }),
        );
        assert!(c.detected);
        assert!(!c.applied);
        assert!(c.requires_confirmation);
        assert_eq!(c.term.as_deref(), Some("Updates"));
        assert!(c.suggested_entry.is_some());
        let none = correction_candidate("Wie ist das Wetter?", None);
        assert!(!none.detected);
        assert!(!none.applied);
    }
}
