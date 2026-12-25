//! V05B Speech Intelligence Layer – engine-independent German text normalization.
//!
//! Screen text and spoken text stay separate. `normalize_spoken` turns a
//! screen answer into a spoken form for local TTS engines (Pocket, Piper,
//! Kokoro, ...): numbers, clock times, dates, currencies, percentages,
//! negative values, temperatures, technical units, abbreviations, hardware
//! designations, version numbers and English technical terms. A configurable
//! pronunciation dictionary supports a general table plus engine-specific
//! overrides (`pocket`, `piper`, `kokoro`).
//!
//! `StreamingNormalizer` works on streamed text chunks and never splits
//! inside numbers, clock times, versions or technical terms.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

// ---------------------------------------------------------------- dictionary

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PronDictionary {
    #[serde(default)]
    pub general: BTreeMap<String, String>,
    #[serde(default)]
    pub engines: BTreeMap<String, BTreeMap<String, String>>,
}

fn builtin_general() -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for (k, v) in [
        ("NVIDIA", "Envidia"),
        ("GeForce", "Gie Force"),
        ("RTX", "R T X"),
        ("GTX", "G T X"),
        ("RX", "R X"),
        ("Qwen", "Kwen"),
        ("Ollama", "Ollama"),
        ("CPU", "C P U"),
        ("GPU", "G P U"),
        ("APU", "A P U"),
        ("NPU", "N P U"),
        ("VRAM", "Vau Ramm"),
        ("GitHub", "Git Hub"),
        ("RAM", "Ramm"),
        ("ROM", "Romm"),
        ("BIOS", "Bios"),
        ("Windows", "Windows"),
        ("SSD", "S S D"),
        ("HDD", "H D D"),
        ("NVMe", "N V Me"),
        ("USB", "U S B"),
        ("API", "A P I"),
        ("KI", "K I"),
        ("OS", "O S"),
        ("DNS", "D D N S"),
        ("IP", "I P"),
        ("TTS", "T T S"),
        ("STT", "S T T"),
        ("Streaming", "Strihming"),
        ("Worker", "Wörker"),
        ("Token", "Touken"),
        ("Cache", "Käsch"),
        ("Update", "Apdeit"),
        ("Updates", "Apdeits"),
        ("E05", "E null fünf"),
        ("Download", "Daunloud"),
        ("Server", "Sörver"),
        ("Router", "Rauter"),
        ("Thread", "Thred"),
        ("Frame", "Freim"),
        ("Prompt", "Prompt"),
        ("Interface", "Interfeis"),
        ("Browser", "Brauser"),
        ("Firmware", "Förmwähr"),
        ("Backend", "Bäckend"),
        ("Frontend", "Fröntend"),
        ("Feature", "Fietscher"),
        ("Debug", "Dibagg"),
        ("Build", "Bild"),
        ("Commit", "Kommit"),
        ("Git", "Gitt"),
        ("Cloud", "Klaud"),
        ("Headset", "Hedsedd"),
    ] {
        m.insert(k.to_string(), v.to_string());
    }
    m
}

fn builtin_engines() -> BTreeMap<String, BTreeMap<String, String>> {
    let mut engines = BTreeMap::new();
    let mut pocket = BTreeMap::new();
    pocket.insert("Gigabyte".to_string(), "Gigabait".to_string());
    pocket.insert("Gigabit".to_string(), "Gigabitt".to_string());
    // V05B-HF03: Pocket-specific German pronunciation. The German Pocket model
    // applies English/ambiguous G2P to these words; the spellings below keep
    // German vowels/consonants and were checked with direct PCM + local STT.
    pocket.insert("Computer".to_string(), "Komputer".to_string());
    pocket.insert("Computers".to_string(), "Komputers".to_string());
    pocket.insert("FERRUM".to_string(), "Ferrum".to_string());
    pocket.insert("Cognitive Evolution".to_string(), "Kognitive Evolution".to_string());
    pocket.insert("Refresh".to_string(), "Riefräsch".to_string());
    engines.insert("pocket".to_string(), pocket);
    engines
}

fn normalize_engine(engine: &str) -> String {
    match engine.trim().to_lowercase().as_str() {
        "pocket" | "pocket6" | "pocket6l" | "pocket-tts" | "pocket_tts" => "pocket".to_string(),
        "" | "general" | "auto" => "general".to_string(),
        other => other.to_string(),
    }
}

impl PronDictionary {
    pub fn builtin() -> Self {
        Self {
            general: builtin_general(),
            engines: builtin_engines(),
        }
    }

    pub fn load(path: &Path) -> Self {
        let mut dict = Self::builtin();
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(file) = serde_json::from_str::<PronDictionary>(&text) {
                for (k, v) in file.general {
                    dict.general.insert(k, v);
                }
                for (engine, map) in file.engines {
                    let entry = dict.engines.entry(normalize_engine(&engine)).or_default();
                    for (k, v) in map {
                        entry.insert(k, v);
                    }
                }
            }
        }
        dict
    }

    pub fn lookup(&self, term: &str, engine: &str) -> Option<String> {
        let key = normalize_engine(engine);
        if let Some(map) = self.engines.get(&key) {
            for (k, v) in map {
                if k.eq_ignore_ascii_case(term) {
                    return Some(v.clone());
                }
            }
        }
        for (k, v) in &self.general {
            if k.eq_ignore_ascii_case(term) {
                return Some(v.clone());
            }
        }
        None
    }
}

// ------------------------------------------------------------------ markdown

fn parse_bracket(chars: &[char], start: usize) -> Option<(Option<String>, usize)> {
    // chars[start] == '['
    let mut j = start + 1;
    let mut label = String::new();
    while j < chars.len() && chars[j] != ']' {
        label.push(chars[j]);
        j += 1;
    }
    if j >= chars.len() {
        return None;
    }
    if j + 1 < chars.len() && chars[j + 1] == '(' {
        let mut k = j + 2;
        let mut url = String::new();
        while k < chars.len() && chars[k] != ')' {
            url.push(chars[k]);
            k += 1;
        }
        if k < chars.len() {
            let lower = url.to_lowercase();
            if lower.starts_with("http://")
                || lower.starts_with("https://")
                || lower.starts_with("mailto:")
                || lower.starts_with("www.")
            {
                return Some((Some(label), k + 1));
            }
        }
        // Bracketed text followed by a non-URL parenthesis: keep it as citation-free text?
        // Treat it like a plain group: drop the parentheses part is safer to keep as citation drop.
        return Some((None, j + 1));
    }
    // Citation / bracket group: dropped from spoken text.
    Some((None, j + 1))
}

pub fn strip_markdown_and_citations(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut text = String::with_capacity(input.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '!' && i + 1 < chars.len() && chars[i + 1] == '[' {
            if let Some((_, next)) = parse_bracket(&chars, i + 1) {
                i = next;
                continue;
            }
        }
        if chars[i] == '[' {
            if let Some((label, next)) = parse_bracket(&chars, i) {
                if let Some(label) = label {
                    text.push_str(&label);
                }
                i = next;
                continue;
            }
        }
        text.push(chars[i]);
        i += 1;
    }
    let mut lines: Vec<String> = Vec::new();
    let mut in_code = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            continue;
        }
        let mut l = trimmed.to_string();
        while l.starts_with('#') {
            l.remove(0);
        }
        let l = l.trim_start_matches('>').trim().to_string();
        let mut l = l;
        for bullet in ["- ", "* ", "• "] {
            if let Some(rest) = l.strip_prefix(bullet) {
                l = rest.trim().to_string();
                break;
            }
        }
        if let Some(pos) = l.find(". ") {
            if pos > 0 && pos <= 3 && l[..pos].chars().all(is_digit) {
                l = l[pos + 2..].trim().to_string();
            }
        }
        lines.push(l);
    }
    let mut joined = lines.join(" ");
    for pat in ["**", "__", "`"] {
        joined = joined.replace(pat, "");
    }
    joined = joined.replace('*', "");
    joined = joined.replace('|', " ");
    joined = joined.replace(" · ", ", ").replace('·', ",");
    collapse_ws(&joined)
}

// -------------------------------------------------------------------- helpers

fn is_digit(c: char) -> bool {
    c.is_ascii_digit()
}

fn collapse_ws(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn boundary_before(chars: &[char], idx: usize) -> bool {
    idx == 0 || !is_word_char(chars[idx - 1])
}

fn boundary_after(chars: &[char], idx: usize) -> bool {
    idx >= chars.len() || !is_word_char(chars[idx])
}

fn replace_abbrev(text: &str, pattern: &str, replacement: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let pat: Vec<char> = pattern.chars().collect();
    if pat.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if i + pat.len() <= chars.len()
            && boundary_before(&chars, i)
            && boundary_after(&chars, i + pat.len())
            && chars[i..i + pat.len()]
                .iter()
                .zip(pat.iter())
                .all(|(a, b)| a.to_lowercase().eq(b.to_lowercase()))
        {
            out.push_str(replacement);
            i += pat.len();
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn expand_abbreviations(text: &str) -> String {
    let patterns: &[(&str, &str)] = &[
        ("z. B.", "zum Beispiel"),
        ("z.B.", "zum Beispiel"),
        ("d. h.", "das heißt"),
        ("d.h.", "das heißt"),
        ("u. a.", "unter anderem"),
        ("u.a.", "unter anderem"),
        ("usw.", "und so weiter"),
        ("bzw.", "beziehungsweise"),
        ("evtl.", "eventuell"),
        ("ggf.", "gegebenenfalls"),
        ("inkl.", "inklusive"),
        ("max.", "maximal"),
        ("ca.", "circa"),
        ("Nr.", "Nummer"),
        ("Dr.", "Doktor"),
        ("Str.", "Straße"),
        ("Mio.", "Millionen"),
        ("Mrd.", "Milliarden"),
    ];
    let mut out = text.to_string();
    for (pat, rep) in patterns {
        out = replace_abbrev(&out, pat, rep);
    }
    out
}

// ---------------------------------------------------------------- cardinals

fn cardinal_under_100(n: u64) -> String {
    const UNITS: [&str; 20] = [
        "null", "eins", "zwei", "drei", "vier", "fünf", "sechs", "sieben", "acht", "neun", "zehn",
        "elf", "zwölf", "dreizehn", "vierzehn", "fünfzehn", "sechzehn", "siebzehn", "achtzehn",
        "neunzehn",
    ];
    const TENS: [&str; 8] = [
        "zwanzig", "dreißig", "vierzig", "fünfzig", "sechzig", "siebzig", "achtzig", "neunzig",
    ];
    if n < 20 {
        return UNITS[n as usize].to_string();
    }
    let t = (n / 10) as usize;
    let u = n % 10;
    if u == 0 {
        return TENS[t - 2].to_string();
    }
    let unit = if u == 1 { "ein" } else { UNITS[u as usize] };
    format!("{unit}und{}", TENS[t - 2])
}

fn cardinal_under_1000(n: u64) -> String {
    if n < 100 {
        return cardinal_under_100(n);
    }
    let h = n / 100;
    let rest = n % 100;
    let prefix = if h == 1 {
        "ein".to_string()
    } else {
        cardinal_under_100(h)
    };
    if rest == 0 {
        format!("{prefix}hundert")
    } else {
        format!("{prefix}hundert{}", cardinal_under_100(rest))
    }
}

pub fn cardinal(n: u64) -> String {
    if n < 1000 {
        return cardinal_under_1000(n);
    }
    if n < 1_000_000 {
        let thousands = n / 1000;
        let rest = n % 1000;
        let prefix = if thousands == 1 {
            "ein".to_string()
        } else {
            cardinal_under_1000(thousands)
        };
        if rest == 0 {
            format!("{prefix}tausend")
        } else {
            format!("{prefix}tausend{}", cardinal_under_1000(rest))
        }
    } else if n < 1_000_000_000 {
        let millions = n / 1_000_000;
        let rest = n % 1_000_000;
        let prefix = if millions == 1 {
            "eine Million".to_string()
        } else {
            format!("{} Millionen", cardinal(millions))
        };
        if rest == 0 {
            prefix
        } else {
            format!("{prefix} {}", cardinal(rest))
        }
    } else {
        digits_to_words(&n.to_string())
    }
}

/// 1100..=1999 spoken as "achtzehnhundertfünfzig" (RPM and years).
fn cardinal_hundreds(n: u64) -> String {
    if (1100..=1999).contains(&n) {
        let h = n / 100;
        let rest = n % 100;
        if rest == 0 {
            format!("{}hundert", cardinal_under_100(h))
        } else {
            format!("{}hundert{}", cardinal_under_100(h), cardinal_under_100(rest))
        }
    } else {
        cardinal(n)
    }
}

fn digits_to_words(digits: &str) -> String {
    digits
        .chars()
        .map(|c| match c.to_digit(10) {
            Some(d) => cardinal_under_100(d as u64),
            None => c.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ------------------------------------------------------------------- numbers

/// Parses a number token into (negative, integer digits, optional fraction digits).
/// Supports German grouped thousands ("1.234,56") and plain dot decimals ("2.75").
fn parse_number(raw: &str) -> Option<(bool, String, Option<String>)> {
    if raw.is_empty() {
        return None;
    }
    let (neg, body) = if let Some(rest) = raw.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = raw.strip_prefix('−') {
        (true, rest)
    } else {
        (false, raw)
    };
    if body.is_empty() || !body.chars().next().map(is_digit).unwrap_or(false) {
        return None;
    }
    if !body.chars().all(|c| c.is_ascii_digit() || c == '.' || c == ',') {
        return None;
    }
    // Comma present: German decimal comma (optionally with dot thousands groups).
    if let Some((int_part, frac_part)) = body.rsplit_once(',') {
        if frac_part.is_empty() || !frac_part.chars().all(is_digit) || int_part.is_empty() {
            return None;
        }
        if int_part.contains(',') {
            return None;
        }
        let int_digits = if int_part.contains('.') {
            let groups: Vec<&str> = int_part.split('.').collect();
            if groups.len() >= 2
                && !groups[0].is_empty()
                && groups[0].len() <= 3
                && groups[0].chars().all(is_digit)
                && groups[1..]
                    .iter()
                    .all(|g| g.len() == 3 && g.chars().all(is_digit))
            {
                groups.concat()
            } else {
                return None;
            }
        } else {
            if !int_part.chars().all(is_digit) {
                return None;
            }
            int_part.to_string()
        };
        return Some((neg, int_digits, Some(frac_part.to_string())));
    }
    let dots = body.matches('.').count();
    if dots == 0 {
        if body.chars().all(is_digit) {
            return Some((neg, body.to_string(), None));
        }
        return None;
    }
    if dots == 1 {
        let (a, b) = body.split_once('.')?;
        if a.is_empty() || b.is_empty() || !a.chars().all(is_digit) || !b.chars().all(is_digit) {
            return None;
        }
        // "1.234" -> thousand grouping; "2.75" -> decimal.
        if b.len() == 3 && a.len() <= 3 && a != "0" {
            return Some((neg, format!("{a}{b}"), None));
        }
        return Some((neg, a.to_string(), Some(b.to_string())));
    }
    let groups: Vec<&str> = body.split('.').collect();
    if groups.len() >= 3
        && !groups[0].is_empty()
        && groups[0].len() <= 3
        && groups[0].chars().all(is_digit)
        && groups[1..].iter().all(|g| g.len() == 3 && g.chars().all(is_digit))
    {
        return Some((neg, groups.concat(), None));
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitSpec {
    Spoken(&'static str),
    Rpm,
    Currency(char),
}

const UNITS: &[(&str, &str)] = &[
    ("GiB/s", "Gibibyte pro Sekunde"),
    ("GB/s", "Gigabyte pro Sekunde"),
    ("MB/s", "Megabyte pro Sekunde"),
    ("TB/s", "Terabyte pro Sekunde"),
    ("km/h", "Kilometer pro Stunde"),
    ("m/s", "Meter pro Sekunde"),
    ("U/min", "Umdrehungen pro Minute"),
    ("°C", "Grad Celsius"),
    ("°F", "Grad Fahrenheit"),
    ("GiB", "Gibibyte"),
    ("MiB", "Mebibyte"),
    ("KiB", "Kibibyte"),
    ("GHz", "Gigahertz"),
    ("MHz", "Megahertz"),
    ("kHz", "Kilohertz"),
    ("RPM", "Umdrehungen pro Minute"),
    ("rpm", "Umdrehungen pro Minute"),
    ("TB", "Terabyte"),
    ("GB", "Gigabyte"),
    ("MB", "Megabyte"),
    ("KB", "Kilobyte"),
    ("kW", "Kilowatt"),
    ("mW", "Milliwatt"),
    ("mV", "Millivolt"),
    ("mA", "Milliampere"),
    ("kg", "Kilogramm"),
    ("Hz", "Hertz"),
    ("°", "Grad"),
    ("%", "Prozent"),
    ("W", "Watt"),
    ("V", "Volt"),
    ("A", "Ampere"),
    ("ms", "Millisekunden"),
    ("s", "Sekunden"),
];

fn unit_lookup(token: &str) -> Option<UnitSpec> {
    if token == "€" {
        return Some(UnitSpec::Currency('€'));
    }
    if token == "$" {
        return Some(UnitSpec::Currency('$'));
    }
    for (u, spoken) in UNITS {
        if token == *u {
            return Some(match *u {
                "RPM" | "rpm" | "U/min" => UnitSpec::Rpm,
                _ => UnitSpec::Spoken(spoken),
            });
        }
    }
    None
}

fn split_attached_unit(core: &str) -> Option<(String, UnitSpec)> {
    for (suffix, sym) in [("€", '€'), ("$", '$')] {
        if let Some(num) = core.strip_suffix(suffix) {
            if !num.is_empty() && parse_number(num).is_some() {
                return Some((num.to_string(), UnitSpec::Currency(sym)));
            }
        }
    }
    let mut candidates: Vec<(&str, &str)> = UNITS.iter().map(|(u, s)| (*u, *s)).collect();
    candidates.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    for (u, spoken) in candidates {
        if let Some(num) = core.strip_suffix(u) {
            if !num.is_empty() && parse_number(num).is_some() {
                let spec = match u {
                    "RPM" | "rpm" | "U/min" => UnitSpec::Rpm,
                    _ => UnitSpec::Spoken(spoken),
                };
                return Some((num.to_string(), spec));
            }
        }
    }
    None
}

fn speak_currency(neg: bool, int_digits: &str, frac: &Option<String>, symbol: char) -> String {
    let unit = if symbol == '$' { "Dollar" } else { "Euro" };
    let sub = "Cent";
    let int_words = if int_digits.len() > 1 && int_digits.starts_with('0') {
        digits_to_words(int_digits)
    } else {
        match int_digits.parse::<u64>() {
            Ok(1) => "ein".to_string(),
            Ok(n) => cardinal(n),
            Err(_) => digits_to_words(int_digits),
        }
    };
    let mut out = String::new();
    if neg {
        out.push_str("minus ");
    }
    out.push_str(&format!("{int_words} {unit}"));
    if let Some(f) = frac {
        let cents: u32 = if f.len() == 1 {
            f.parse::<u32>().unwrap_or(0) * 10
        } else {
            f[..2].parse::<u32>().unwrap_or(0)
        };
        if cents > 0 {
            out.push_str(&format!(" und {} {sub}", cardinal(cents as u64)));
        }
    }
    out
}

fn speak_quantity(neg: bool, int_digits: &str, frac: &Option<String>, spec: Option<UnitSpec>) -> String {
    if let Some(UnitSpec::Currency(sym)) = spec {
        return speak_currency(neg, int_digits, frac, sym);
    }
    let mut parts: Vec<String> = Vec::new();
    if neg {
        parts.push("minus".to_string());
    }
    let int_words = if int_digits.len() > 1 && int_digits.starts_with('0') {
        digits_to_words(int_digits)
    } else {
        match int_digits.parse::<u64>() {
            Ok(n) => {
                if matches!(spec, Some(UnitSpec::Rpm)) {
                    cardinal_hundreds(n)
                } else {
                    cardinal(n)
                }
            }
            Err(_) => digits_to_words(int_digits),
        }
    };
    parts.push(int_words);
    if let Some(f) = frac {
        parts.push("Komma".to_string());
        parts.push(digits_to_words(f));
    }
    match spec {
        Some(UnitSpec::Spoken(rep)) => parts.push(rep.to_string()),
        Some(UnitSpec::Rpm) => parts.push("Umdrehungen pro Minute".to_string()),
        Some(UnitSpec::Currency(_)) | None => {}
    }
    parts.join(" ")
}

fn speak_model_number(int_digits: &str) -> String {
    match int_digits.parse::<u64>() {
        Ok(n) => {
            let high = n / 100;
            let low = n % 100;
            if int_digits.len() == 4 && (10..=99).contains(&high) && low < 100 {
                if low == 0 {
                    cardinal(high)
                } else {
                    format!("{} {}", cardinal(high), cardinal(low))
                }
            } else {
                cardinal(n)
            }
        }
        Err(_) => digits_to_words(int_digits),
    }
}

// ----------------------------------------------------- time / date / version

const MONTHS: [&str; 12] = [
    "Januar", "Februar", "März", "April", "Mai", "Juni", "Juli", "August", "September", "Oktober",
    "November", "Dezember",
];

fn speak_time(core: &str) -> Option<String> {
    let (h, m) = core.split_once(':')?;
    if h.is_empty() || h.len() > 2 || !h.chars().all(is_digit) {
        return None;
    }
    if m.len() != 2 || !m.chars().all(is_digit) {
        return None;
    }
    let hour: u32 = h.parse().ok()?;
    let minute: u32 = m.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    let hw = cardinal(hour as u64);
    if minute == 0 {
        Some(format!("{hw} Uhr"))
    } else {
        Some(format!("{hw} Uhr {}", cardinal(minute as u64)))
    }
}

fn speak_iso_date(raw: &str) -> Option<String> {
    let trailing_dot = raw.ends_with('.');
    let body = raw.strip_suffix('.').unwrap_or(raw);
    let parts: Vec<&str> = body.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    if parts[0].len() != 4
        || parts[1].is_empty()
        || parts[1].len() > 2
        || parts[2].is_empty()
        || parts[2].len() > 2
    {
        return None;
    }
    if !parts.iter().all(|p| p.chars().all(is_digit)) {
        return None;
    }
    let year: u32 = parts[0].parse().ok()?;
    let month: u32 = parts[1].parse().ok()?;
    let day: u32 = parts[2].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let said = format!(
        "{} {} {}",
        cardinal(day as u64),
        MONTHS[(month - 1) as usize],
        cardinal(year as u64)
    );
    Some(if trailing_dot { format!("{said}.") } else { said })
}

fn speak_date_raw(raw: &str) -> Option<String> {
    if let Some(said) = speak_iso_date(raw) {
        return Some(said);
    }
    let trailing_dot = raw.ends_with('.');
    let body = raw.strip_suffix('.').unwrap_or(raw);
    let parts: Vec<&str> = body.split('.').collect();
    if parts.len() == 3 {
        if parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(is_digit))
            && parts[2].len() == 4
            && parts[0].len() <= 2
            && parts[1].len() <= 2
        {
            let day: u32 = parts[0].parse().ok()?;
            let month: u32 = parts[1].parse().ok()?;
            let year: u32 = parts[2].parse().ok()?;
            if (1..=31).contains(&day) && (1..=12).contains(&month) {
                let said = format!(
                    "{} {} {}",
                    cardinal(day as u64),
                    MONTHS[(month - 1) as usize],
                    cardinal(year as u64)
                );
                return Some(if trailing_dot { format!("{said}.") } else { said });
            }
        }
    } else if parts.len() == 2 && trailing_dot {
        if parts.iter().all(|p| !p.is_empty() && p.chars().all(is_digit)) {
            let day: u32 = parts[0].parse().ok()?;
            let month: u32 = parts[1].parse().ok()?;
            if (1..=31).contains(&day) && (1..=12).contains(&month) {
                return Some(format!(
                    "{} {}",
                    cardinal(day as u64),
                    MONTHS[(month - 1) as usize]
                ));
            }
        }
    }
    None
}

fn speak_version_raw(raw: &str) -> Option<String> {
    let (body, trailing_dot) = match raw.strip_suffix('.') {
        Some(b) => (b, true),
        None => (raw, false),
    };
    if body.is_empty() {
        return None;
    }
    let has_v = body.starts_with('v') || body.starts_with('V');
    let core = if has_v { &body[1..] } else { body };
    if core.is_empty() {
        return None;
    }
    let groups: Vec<&str> = core.split('.').collect();
    if groups.len() < 2 {
        return None;
    }
    if !groups
        .iter()
        .all(|g| !g.is_empty() && g.chars().all(is_digit))
    {
        return None;
    }
    let is_version = has_v
        || groups.len() >= 3
        || (groups[0].starts_with('0') && groups[0].len() > 1)
        || (groups[1].starts_with('0') && groups[1].len() > 1);
    if !is_version {
        return None;
    }
    let said_groups: Vec<String> = groups.iter().map(|g| digits_to_words(g)).collect();
    let mut said = said_groups.join(" Punkt ");
    if has_v {
        said = format!("Version {said}");
    }
    if trailing_dot {
        said.push('.');
    }
    Some(said)
}

// ------------------------------------------------------- hardware / identifier

const MODEL_PREFIXES: &[&str] = &["RTX", "GTX", "RX", "Arc", "Quadro"];

fn is_model_prefix(core: &str) -> bool {
    MODEL_PREFIXES.iter().any(|p| p.eq_ignore_ascii_case(core))
}

fn speak_hardware_token(core: &str) -> Option<String> {
    if let Some(rest) = core.strip_prefix("DDR") {
        if !rest.is_empty() && rest.chars().all(is_digit) {
            let n: u64 = rest.parse().ok()?;
            return Some(format!("D D R {}", cardinal(n)));
        }
    }
    if let Some(rest) = core.strip_prefix('i') {
        let chars: Vec<char> = rest.chars().collect();
        let mut idx = 0;
        let mut first = String::new();
        while idx < chars.len() && chars[idx].is_ascii_digit() {
            first.push(chars[idx]);
            idx += 1;
        }
        if first.is_empty() {
            return None;
        }
        let mut second = String::new();
        if idx < chars.len() && chars[idx] == '-' {
            idx += 1;
            while idx < chars.len() && chars[idx].is_ascii_digit() {
                second.push(chars[idx]);
                idx += 1;
            }
        }
        let suffix: String = chars[idx..].iter().collect();
        if !suffix.chars().all(|c| c.is_ascii_alphabetic()) {
            return None;
        }
        if second.is_empty() && suffix.is_empty() {
            return None;
        }
        let mut out = format!("i {}", cardinal(first.parse().ok()?));
        if !second.is_empty() {
            out.push(' ');
            if second.len() == 5 && !second.starts_with('0') {
                let high: u64 = second[..2].parse().ok()?;
                let low: u64 = second[2..].parse().ok()?;
                out.push_str(&cardinal(high));
                out.push(' ');
                out.push_str(&cardinal(low));
            } else {
                let n: u64 = second.parse().ok()?;
                out.push_str(&cardinal(n));
            }
        }
        if !suffix.is_empty() {
            out.push(' ');
            let spelled: Vec<String> = suffix
                .chars()
                .map(|c| c.to_ascii_uppercase().to_string())
                .collect();
            out.push_str(&spelled.join(" "));
        }
        return Some(out);
    }
    None
}

fn speak_alpha_digit(core: &str, engine: &str, dict: &PronDictionary) -> Option<String> {
    let chars: Vec<char> = core.chars().collect();
    let mut idx = chars.len();
    while idx > 0 && chars[idx - 1].is_ascii_digit() {
        idx -= 1;
    }
    if idx == 0 || idx == chars.len() {
        return None;
    }
    let prefix: String = chars[..idx].iter().collect();
    let digits: String = chars[idx..].iter().collect();
    let mapped = dict.lookup(&prefix, engine)?;
    let n: u64 = digits.parse().ok()?;
    Some(format!("{} {}", mapped, cardinal(n)))
}

const SPELLED_EXTENSIONS: &[&str] = &[
    "toml", "json", "yaml", "yml", "wav", "onnx", "py", "exe", "md", "txt", "log", "rs", "js",
    "mjs", "html", "css", "png", "jpg", "jpeg", "pdf", "zip", "bat", "ps1", "sh", "csv", "xml",
    "ini", "cfg", "dll",
];

fn speak_identifier(core: &str) -> Option<String> {
    if !core.contains('.') || !core.chars().any(|c| c.is_alphabetic()) {
        return None;
    }
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() < 2 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    if !parts
        .iter()
        .all(|p| p.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-'))
    {
        return None;
    }
    let mut said: Vec<String> = Vec::new();
    for (idx, part) in parts.iter().enumerate() {
        let cleaned = part.replace('_', " ").replace('-', " ");
        let is_last = idx + 1 == parts.len();
        if is_last {
            let lower = cleaned.to_lowercase();
            if SPELLED_EXTENSIONS.contains(&lower.as_str()) {
                said.push(
                    lower
                        .chars()
                        .map(|c| c.to_string())
                        .collect::<Vec<_>>()
                        .join(" "),
                );
                continue;
            }
        }
        said.push(cleaned);
    }
    Some(said.join(" Punkt "))
}

fn is_url(core: &str) -> bool {
    let lower = core.to_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("www.")
}

fn speak_url(token: &str) -> String {
    let mut rest = token;
    for prefix in ["https://", "http://"] {
        if let Some(stripped) = rest.strip_prefix(prefix) {
            rest = stripped;
        }
    }
    let mut parts: Vec<String> = Vec::new();
    if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case("www.") {
        parts.push("w w w Punkt".to_string());
        rest = &rest[4..];
    }
    let rest_no_query = rest.split(['?', '#']).next().unwrap_or(rest);
    let (host, path) = match rest_no_query.find('/') {
        Some(idx) => (&rest_no_query[..idx], Some(&rest_no_query[idx..])),
        None => (rest_no_query, None),
    };
    let host_words: Vec<String> = host
        .split('.')
        .filter(|s| !s.is_empty())
        .map(|label| label.split(':').next().unwrap_or(label).to_string())
        .collect();
    parts.push(host_words.join(" Punkt "));
    if let Some(p) = path {
        let segs: Vec<String> = p
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| s.replace('_', " ").replace('-', " "))
            .collect();
        if !segs.is_empty() {
            parts.push("Schrägstrich".to_string());
            parts.push(segs.join(" Schrägstrich "));
        }
    }
    parts.join(" ").trim().to_string()
}

fn split_wrapping(token: &str) -> (&str, &str, &str) {
    let chars: Vec<(usize, char)> = token.char_indices().collect();
    let start_chars: &[char] = &['(', '[', '{', '"', '\'', '„', '“', '«'];
    let end_chars: &[char] = &[
        '.', ',', ';', ':', '!', '?', ')', ']', '}', '"', '\'', '»', '“',
    ];
    let mut start = 0usize;
    let mut idx = 0usize;
    while idx < chars.len()
        && start_chars.contains(&chars[idx].1)
        && idx + 1 < chars.len()
    {
        start = chars[idx].0 + chars[idx].1.len_utf8();
        idx += 1;
    }
    let mut end = token.len();
    let mut j = chars.len();
    while j > idx {
        let (byte, ch) = chars[j - 1];
        if byte < start {
            break;
        }
        if end_chars.contains(&ch) {
            end = byte;
            j -= 1;
            continue;
        }
        break;
    }
    if end < start {
        end = start;
    }
    (prefix_slice(token, start), &token[start..end], &token[end..])
}

fn prefix_slice(token: &str, start: usize) -> &str {
    &token[..start]
}

fn cleanup_spacing(input: &str) -> String {
    let mut out = input.to_string();
    loop {
        let before = out.len();
        for (from, to) in [
            (" .", "."),
            (" ,", ","),
            (" ;", ";"),
            (" :", ":"),
            (" !", "!"),
            (" ?", "?"),
            (" )", ")"),
            (" ]", "]"),
            ("( ", "("),
            ("[ ", "["),
            (" »", "»"),
            (" «", "«"),
        ] {
            out = out.replace(from, to);
        }
        if out.len() == before {
            break;
        }
    }
    collapse_ws(&out)
}

// -------------------------------------------------------------- dictionary pass

fn apply_dictionary(text: &str, engine: &str, dict: &PronDictionary) -> String {
    let key = normalize_engine(engine);
    let mut merged: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in &dict.general {
        merged.insert(k.clone(), v.clone());
    }
    if let Some(map) = dict.engines.get(&key) {
        for (k, v) in map {
            // Engine override is case-insensitive: drop a general key that only
            // differs in case before inserting.
            let existing: Option<String> = merged
                .keys()
                .find(|ek| ek.eq_ignore_ascii_case(k))
                .cloned();
            if let Some(ek) = existing {
                merged.remove(&ek);
            }
            merged.insert(k.clone(), v.clone());
        }
    }
    let mut entries: Vec<(String, String, usize)> = merged
        .into_iter()
        .map(|(k, v)| {
            let n = k.chars().count();
            (k.to_lowercase(), v, n)
        })
        .collect();
    entries.sort_by(|a, b| b.2.cmp(&a.2));

    let chars: Vec<char> = text.chars().collect();
    let mut cropped: Vec<(usize, char)> = Vec::with_capacity(chars.len());
    let mut byte_pos = 0usize;
    for ch in &chars {
        cropped.push((byte_pos, *ch));
        byte_pos += ch.len_utf8();
    }
    let mut out = String::with_capacity(text.len() + 32);
    let mut i = 0usize;
    while i < chars.len() {
        let char_ok_before = i == 0 || !is_word_char(chars[i - 1]);
        let mut replaced = false;
        if char_ok_before {
            for (k_lower, replacement, key_len) in &entries {
                if i + *key_len <= chars.len() {
                    if chars
                        .get(i + *key_len)
                        .map(|c| is_word_char(*c))
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    let slice_chars: String = chars[i..i + *key_len]
                        .iter()
                        .flat_map(|c| c.to_lowercase())
                        .collect();
                    // "ROM" is read-only memory, "Rom" is the city: exact spelling only.
                    let city_of_rome = k_lower == "rom" && !chars[i..i + *key_len].iter().all(|c| c.is_uppercase());
                    if slice_chars.chars().count() == *key_len && slice_chars == *k_lower && !city_of_rome {
                        out.push_str(replacement);
                        i += *key_len;
                        replaced = true;
                        break;
                    }
                }
            }
        }
        if !replaced {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn strip_duplicate_version_prefix(tokens: &[&str], i: usize, said: String) -> String {
    if said.starts_with("Version ") && i > 0 {
        let prev = tokens[i - 1].trim_matches(|c: char| !c.is_alphanumeric());
        if prev.eq_ignore_ascii_case("version") {
            return said["Version ".len()..].to_string();
        }
    }
    said
}

// ------------------------------------------------------------------ normalize

pub fn normalize_spoken(input: &str, engine: &str, dict: &PronDictionary) -> String {
    let stripped = strip_markdown_and_citations(input);
    let collapsed = collapse_ws(&stripped);
    if collapsed.is_empty() {
        return String::new();
    }
    let expanded = expand_abbreviations(&collapsed);
    let tokens: Vec<&str> = expanded.split_whitespace().collect();
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0usize;
    let mut prev_model = false;

    while i < tokens.len() {
        let raw = tokens[i];
        if raw.is_empty() {
            i += 1;
            continue;
        }
        // Dates and versions are detected on the raw token so a trailing
        // sentence period is not lost.
        if let Some(said) = speak_date_raw(raw) {
            parts.push(said);
            prev_model = false;
            i += 1;
            continue;
        }
        if let Some(said) = speak_version_raw(raw) {
            parts.push(strip_duplicate_version_prefix(&tokens, i, said));
            prev_model = false;
            i += 1;
            continue;
        }
        let (prefix, core, punct) = split_wrapping(raw);
        if core.is_empty() {
            parts.push(raw.to_string());
            i += 1;
            continue;
        }
        // Dates/versions with surrounding punctuation or parentheses.
        if let Some(said) = speak_date_raw(core) {
            parts.push(format!("{prefix}{said}{punct}"));
            prev_model = false;
            i += 1;
            continue;
        }
        if let Some(said) = speak_version_raw(core) {
            let said = strip_duplicate_version_prefix(&tokens, i, said);
            parts.push(format!("{prefix}{said}{punct}"));
            prev_model = false;
            i += 1;
            continue;
        }
        if is_url(core) {
            parts.push(format!("{prefix}{}{punct}", speak_url(core)));
            prev_model = false;
            i += 1;
            continue;
        }
        if let Some(t) = speak_time(core) {
            let mut said = format!("{prefix}{t}{punct}");
            let mut consumed = 0usize;
            if let Some(next_raw) = tokens.get(i + 1) {
                let (_np, next_core, next_punct) = split_wrapping(next_raw);
                if next_core.eq_ignore_ascii_case("Uhr") {
                    if !next_punct.is_empty() {
                        said.push_str(next_punct);
                    }
                    consumed = 1;
                }
            }
            parts.push(said);
            prev_model = false;
            i += 1 + consumed;
            continue;
        }
        if let Some((num_raw, spec)) = split_attached_unit(core) {
            if let Some((neg, int_digits, frac)) = parse_number(&num_raw) {
                let said = speak_quantity(neg, &int_digits, &frac, Some(spec));
                parts.push(format!("{prefix}{said}{punct}"));
                prev_model = false;
                i += 1;
                continue;
            }
        }
        if let Some(said) = speak_hardware_token(core) {
            parts.push(format!("{prefix}{said}{punct}"));
            prev_model = false;
            i += 1;
            continue;
        }
        if let Some((neg, int_digits, frac)) = parse_number(core) {
            if let Some(next_raw) = tokens.get(i + 1) {
                let (_np, next_core, next_punct) = split_wrapping(next_raw);
                if let Some(spec) = unit_lookup(next_core) {
                    let said = speak_quantity(neg, &int_digits, &frac, Some(spec));
                    parts.push(format!("{prefix}{said}{punct}{next_punct}"));
                    prev_model = false;
                    i += 2;
                    continue;
                }
            }
            let said = if prev_model && frac.is_none() && !neg {
                speak_model_number(&int_digits)
            } else {
                speak_quantity(neg, &int_digits, &frac, None)
            };
            parts.push(format!("{prefix}{said}{punct}"));
            prev_model = false;
            i += 1;
            continue;
        }
        if let Some(said) = speak_alpha_digit(core, engine, dict) {
            parts.push(format!("{prefix}{said}{punct}"));
            prev_model = false;
            i += 1;
            continue;
        }
        if let Some(said) = speak_identifier(core) {
            parts.push(format!("{prefix}{said}{punct}"));
            prev_model = false;
            i += 1;
            continue;
        }
        prev_model = is_model_prefix(core);
        parts.push(raw.to_string());
        i += 1;
    }

    let joined = parts.join(" ");
    let cleaned = cleanup_spacing(&joined);
    let spoken = apply_dictionary(&cleaned, engine, dict);
    cleanup_spacing(&spoken)
}

// --------------------------------------------------------- streaming normalizer

pub struct StreamingNormalizer {
    engine: String,
    dict: PronDictionary,
    pending: String,
}

fn ends_sentence_word(token: &str) -> bool {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() < 2 {
        return false;
    }
    let last = *chars.last().unwrap();
    let prev = chars[chars.len() - 2];
    match last {
        '!' | '?' => prev.is_alphabetic(),
        '.' => {
            if !prev.is_alphabetic() {
                return false;
            }
            // Very short abbreviations ("z.", "d.", "u.") are held so "z. B." can form.
            let letters = chars[..chars.len() - 1].iter().filter(|c| c.is_alphabetic()).count();
            if letters <= 2 && chars.iter().all(|c| c.is_alphabetic() || *c == '.') {
                return false;
            }
            true
        }
        ',' | ';' | ':' => prev.is_alphabetic() || prev == ')' || prev == ']',
        _ => false,
    }
}

fn looks_numeric(token: &str) -> bool {
    token.chars().any(is_digit)
}

fn is_short_dot_abbrev(token: &str) -> bool {
    token.ends_with('.')
        && token.chars().all(|c| c.is_alphabetic() || c == '.')
        && token.chars().filter(|c| c.is_alphabetic()).count() <= 2
}

fn safe_split_index(pending: &str) -> Option<usize> {
    if pending.is_empty() {
        return None;
    }
    let last_char = pending.chars().last().unwrap();
    if last_char.is_whitespace() {
        // Hold a trailing bare number or short abbreviation until the next token
        // is known, so a unit ("2,75" + "GHz") or "z." + "B." still combines.
        let trimmed = pending.trim_end();
        if !trimmed.is_empty() {
            let last_tok_start = trimmed
                .char_indices()
                .rev()
                .find(|(_, c)| c.is_whitespace())
                .map(|(i, c)| i + c.len_utf8())
                .unwrap_or(0);
            let last_token = &trimmed[last_tok_start..];
            if looks_numeric(last_token) || is_short_dot_abbrev(last_token) {
                return Some(last_tok_start);
            }
        }
        return Some(pending.len());
    }
    // Hold back from an unmatched citation bracket.
    if let Some(open) = pending.rfind('[') {
        if pending[open..].find(']').is_none() {
            return if open == 0 { None } else { Some(open) };
        }
    }
    let (last_ws_idx, token_start) = match pending.char_indices().rev().find(|(_, c)| c.is_whitespace()) {
        Some((idx, c)) => (Some(idx + c.len_utf8()), idx + c.len_utf8()),
        None => (None, 0usize),
    };
    let _ = last_ws_idx;
    let trailing = &pending[token_start..];
    if trailing.is_empty() {
        return Some(pending.len());
    }
    if ends_sentence_word(trailing) {
        return Some(pending.len());
    }
    if token_start == 0 {
        return None;
    }
    // Trailing token is incomplete. Hold it; also hold the previous token when
    // that token is a model prefix or a numeric value (e.g. "RTX 3", "54 °").
    let prev_region = pending[..token_start].trim_end();
    if prev_region.is_empty() {
        return Some(0);
    }
    let prev_start = prev_region
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let prev_token = &pending[prev_start..prev_region.len()];
    if is_model_prefix(prev_token) || looks_numeric(prev_token) {
        return Some(prev_start);
    }
    Some(token_start)
}

impl StreamingNormalizer {
    pub fn new(engine: &str, dict: PronDictionary) -> Self {
        Self {
            engine: normalize_engine(engine),
            dict,
            pending: String::new(),
        }
    }

    pub fn push(&mut self, chunk: &str) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        self.pending.push_str(chunk);
        if self.pending.trim().is_empty() {
            self.pending.clear();
            return " ".to_string();
        }
        let Some(safe_end) = safe_split_index(&self.pending) else {
            return String::new();
        };
        if safe_end == 0 {
            return String::new();
        }
        let rest = self.pending.split_off(safe_end);
        let piece = std::mem::replace(&mut self.pending, rest);
        let ends_ws = piece.chars().last().map(|c| c.is_whitespace()).unwrap_or(false);
        let rendered = normalize_spoken(&piece, &self.engine, &self.dict);
        if rendered.is_empty() {
            return String::new();
        }
        if ends_ws {
            format!("{rendered} ")
        } else {
            rendered
        }
    }

    pub fn flush(&mut self) -> String {
        let rest = std::mem::take(&mut self.pending);
        normalize_spoken(&rest, &self.engine, &self.dict)
    }
}

// ----------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn dict() -> PronDictionary {
        PronDictionary::builtin()
    }

    fn norm(text: &str) -> String {
        normalize_spoken(text, "general", &dict())
    }

    fn norm_engine(text: &str, engine: &str) -> String {
        normalize_spoken(text, engine, &dict())
    }

    #[test]
    fn t01_numbers_zero_one() {
        assert_eq!(norm("0"), "null");
        assert_eq!(norm("1"), "eins");
        assert_eq!(norm("2"), "zwei");
    }

    #[test]
    fn t02_numbers_small() {
        assert_eq!(norm("3"), "drei");
        assert_eq!(norm("7"), "sieben");
        assert_eq!(norm("9"), "neun");
    }

    #[test]
    fn t03_numbers_teens() {
        assert_eq!(norm("10"), "zehn");
        assert_eq!(norm("11"), "elf");
        assert_eq!(norm("19"), "neunzehn");
    }

    #[test]
    fn t04_numbers_tens() {
        assert_eq!(norm("21"), "einundzwanzig");
        assert_eq!(norm("53"), "dreiundfünfzig");
        assert_eq!(norm("99"), "neunundneunzig");
    }

    #[test]
    fn t05_numbers_hundreds() {
        assert_eq!(norm("100"), "einhundert");
        assert_eq!(norm("101"), "einhunderteins");
        assert_eq!(norm("250"), "zweihundertfünfzig");
    }

    #[test]
    fn t06_numbers_thousands() {
        assert_eq!(norm("1000"), "eintausend");
        assert_eq!(norm("3080"), "dreitausendachtzig");
        assert_eq!(norm("16000"), "sechzehntausend");
    }

    #[test]
    fn t07_numbers_2026() {
        assert_eq!(norm("2026"), "zweitausendsechsundzwanzig");
    }

    #[test]
    fn t08_cardinal_large_digits_fallback() {
        assert_eq!(cardinal(0), "null");
        assert_eq!(cardinal(100), "einhundert");
        assert_eq!(cardinal(101), "einhunderteins");
        assert_eq!(cardinal(1000), "eintausend");
        assert_eq!(cardinal(1234), "eintausendzweihundertvierunddreißig");
    }

    #[test]
    fn t09_decimal_comma() {
        assert_eq!(norm("2,75"), "zwei Komma sieben fünf");
        assert_eq!(norm("0,03"), "null Komma null drei");
        assert_eq!(norm("14,7"), "vierzehn Komma sieben");
    }

    #[test]
    fn t10_decimal_dot() {
        assert_eq!(norm("2.75"), "zwei Komma sieben fünf");
        assert_eq!(norm("0.5"), "null Komma fünf");
    }

    #[test]
    fn t11_thousands_grouped_decimal() {
        assert_eq!(norm("1.234,56"), "eintausendzweihundertvierunddreißig Komma fünf sechs");
        assert_eq!(norm("1.234"), "eintausendzweihundertvierunddreißig");
    }

    #[test]
    fn t12_leading_zero_number() {
        assert_eq!(norm("007"), "null null sieben");
    }

    #[test]
    fn t13_negative_minus() {
        assert_eq!(norm("-3,5"), "minus drei Komma fünf");
        assert_eq!(norm("-42"), "minus zweiundvierzig");
    }

    #[test]
    fn t14_negative_unicode_minus() {
        assert_eq!(norm("−5"), "minus fünf");
    }

    #[test]
    fn t15_times_full_hour() {
        assert_eq!(norm("14:00"), "vierzehn Uhr");
        assert_eq!(norm("17:00"), "siebzehn Uhr");
    }

    #[test]
    fn t16_times_minutes() {
        assert_eq!(norm("14:30"), "vierzehn Uhr dreißig");
        assert_eq!(norm("23:59"), "dreiundzwanzig Uhr neunundfünfzig");
    }

    #[test]
    fn t17_times_leading_zero_minute() {
        assert_eq!(norm("09:05"), "neun Uhr fünf");
    }

    #[test]
    fn t18_times_invalid_ratio_unchanged() {
        assert_eq!(norm("16:9"), "16:9");
    }

    #[test]
    fn t19_times_invalid_values_unchanged() {
        assert_eq!(norm("25:61"), "25:61");
    }

    #[test]
    fn t20_time_with_uhr_word() {
        assert_eq!(norm("14:30 Uhr"), "vierzehn Uhr dreißig");
        assert_eq!(norm("Um 14:00 Uhr."), "Um vierzehn Uhr.");
    }

    #[test]
    fn t21_dates_german() {
        assert_eq!(norm("16.12.2026"), "sechzehn Dezember zweitausendsechsundzwanzig");
    }

    #[test]
    fn t22_dates_iso() {
        assert_eq!(norm("2026-12-16"), "sechzehn Dezember zweitausendsechsundzwanzig");
    }

    #[test]
    fn t23_dates_single_digit() {
        assert_eq!(norm("1.5.2025"), "eins Mai zweitausendfünfundzwanzig");
    }

    #[test]
    fn t24_dates_with_trailing_period() {
        assert_eq!(norm("Am 16.12.2026."), "Am sechzehn Dezember zweitausendsechsundzwanzig.");
    }

    #[test]
    fn t25_day_month_period_date() {
        assert_eq!(norm("Am 24.12."), "Am vierundzwanzig Dezember");
    }

    #[test]
    fn t26_date_not_confused_with_version() {
        assert_eq!(norm("16.12.2026"), "sechzehn Dezember zweitausendsechsundzwanzig");
        assert!(!norm("16.12.2026").contains("Punkt"));
    }

    #[test]
    fn t27_currency_full() {
        assert_eq!(
            norm("149,99 €"),
            "einhundertneunundvierzig Euro und neunundneunzig Cent"
        );
    }

    #[test]
    fn t28_currency_without_cents() {
        assert_eq!(norm("149 €"), "einhundertneunundvierzig Euro");
    }

    #[test]
    fn t29_currency_zero_euro() {
        assert_eq!(norm("0,50 €"), "null Euro und fünfzig Cent");
    }

    #[test]
    fn t30_currency_dollar() {
        assert_eq!(norm("12,05 $"), "zwölf Dollar und fünf Cent");
    }

    #[test]
    fn t31_currency_attached_sign() {
        assert_eq!(norm("149,99€"), "einhundertneunundvierzig Euro und neunundneunzig Cent");
    }

    #[test]
    fn t32_percent_space() {
        assert_eq!(norm("14,7 %"), "vierzehn Komma sieben Prozent");
        assert_eq!(norm("0,03 %"), "null Komma null drei Prozent");
    }

    #[test]
    fn t33_percent_attached() {
        assert_eq!(norm("14,7%"), "vierzehn Komma sieben Prozent");
        assert_eq!(norm("0,03%"), "null Komma null drei Prozent");
    }

    #[test]
    fn t34_percent_whole() {
        assert_eq!(norm("100 %"), "einhundert Prozent");
    }

    #[test]
    fn t35_negative_temperature() {
        assert_eq!(norm("-5 °C"), "minus fünf Grad Celsius");
    }

    #[test]
    fn t36_temperature_attached() {
        assert_eq!(norm("54°C"), "vierundfünfzig Grad Celsius");
        assert_eq!(norm("54°C."), "vierundfünfzig Grad Celsius.");
    }

    #[test]
    fn t37_temperature_fahrenheit() {
        assert_eq!(norm("72 °F"), "zweiundsiebzig Grad Fahrenheit");
    }

    #[test]
    fn t38_temperature_written_out() {
        assert_eq!(norm("54 Grad Celsius"), "vierundfünfzig Grad Celsius");
    }

    #[test]
    fn t39_unit_gb() {
        assert_eq!(norm("32 GB"), "zweiunddreißig Gigabyte");
    }

    #[test]
    fn t40_unit_gb_attached() {
        assert_eq!(norm("32GB"), "zweiunddreißig Gigabyte");
    }

    #[test]
    fn t41_unit_tb_decimal() {
        assert_eq!(norm("1,5 TB"), "eins Komma fünf Terabyte");
    }

    #[test]
    fn t42_unit_ghz() {
        assert_eq!(norm("2,75 GHz"), "zwei Komma sieben fünf Gigahertz");
        assert_eq!(norm("4,67GHz"), "vier Komma sechs sieben Gigahertz");
    }

    #[test]
    fn t43_unit_frequency_small() {
        assert_eq!(norm("500 MHz"), "fünfhundert Megahertz");
        assert_eq!(norm("24 kHz"), "vierundzwanzig Kilohertz");
        assert_eq!(norm("60 Hz"), "sechzig Hertz");
    }

    #[test]
    fn t44_unit_data_rates() {
        assert_eq!(norm("12 MB/s"), "zwölf Megabyte pro Sekunde");
        assert_eq!(norm("3,5 GB/s"), "drei Komma fünf Gigabyte pro Sekunde");
    }

    #[test]
    fn t45_unit_power_voltage_current() {
        assert_eq!(norm("250 W"), "zweihundertfünfzig Watt");
        assert_eq!(norm("1,2 V"), "eins Komma zwei Volt");
        assert_eq!(norm("500 mA"), "fünfhundert Milliampere");
    }

    #[test]
    fn t46_unit_ms_seconds_kg() {
        assert_eq!(norm("250 ms"), "zweihundertfünfzig Millisekunden");
        assert_eq!(norm("5 s"), "fünf Sekunden");
        assert_eq!(norm("2,5 kg"), "zwei Komma fünf Kilogramm");
    }

    #[test]
    fn t47_rpm_four_digit() {
        assert_eq!(norm("1850 RPM"), "achtzehnhundertfünfzig Umdrehungen pro Minute");
    }

    #[test]
    fn t48_rpm_lowercase_and_u_min() {
        assert_eq!(norm("1200 rpm"), "zwölfhundert Umdrehungen pro Minute");
        assert_eq!(norm("900 U/min"), "neunhundert Umdrehungen pro Minute");
    }

    #[test]
    fn t49_abbreviations_common() {
        assert_eq!(norm("z.B. die CPU"), "zum Beispiel die C P U");
        assert_eq!(norm("z. B. die GPU"), "zum Beispiel die G P U");
    }

    #[test]
    fn t50_abbreviations_more() {
        assert_eq!(norm("d.h. ca. 5 usw."), "das heißt circa fünf und so weiter");
        assert_eq!(norm("bzw. evtl. ggf. inkl. max. Nr. Dr. Str."), "beziehungsweise eventuell gegebenenfalls inklusive maximal Nummer Doktor Straße");
    }

    #[test]
    fn t51_abbreviations_mio_mrd() {
        assert_eq!(norm("12 Mio. und 3 Mrd."), "zwölf Millionen und drei Milliarden");
    }

    #[test]
    fn t52_hardware_rtx() {
        assert_eq!(norm("RTX 3080"), "R T X dreißig achtzig");
        assert_eq!(norm("Die RTX 3080 läuft."), "Die R T X dreißig achtzig läuft.");
    }

    #[test]
    fn t53_hardware_gtx_rx() {
        assert_eq!(norm("GTX 1080"), "G T X zehn achtzig");
        assert_eq!(norm("RX 7900"), "R X neunundsiebzig");
    }

    #[test]
    fn t54_hardware_core_i9() {
        assert_eq!(norm("Core i9-12900KF"), "Core i neun zwölf neunhundert K F");
    }

    #[test]
    fn t55_hardware_ddr4() {
        assert_eq!(norm("DDR4"), "D D R vier");
    }

    #[test]
    fn t56_version_v_prefix() {
        assert_eq!(norm("v1.2.3"), "Version eins Punkt zwei Punkt drei");
    }

    #[test]
    fn t57_version_four_groups() {
        assert_eq!(norm("0.0.1.3"), "null Punkt null Punkt eins Punkt drei");
    }

    #[test]
    fn t58_version_three_groups() {
        assert_eq!(norm("Version 2.0.1."), "Version zwei Punkt null Punkt eins.");
    }

    #[test]
    fn t59_version_two_groups_decimal() {
        assert_eq!(norm("0.5"), "null Komma fünf");
        assert_eq!(norm("v0.9"), "Version null Punkt neun");
    }

    #[test]
    fn t60_identifier_toml() {
        assert_eq!(norm("config.toml"), "config Punkt t o m l");
    }

    #[test]
    fn t61_identifier_py() {
        assert_eq!(norm("wake_worker.py"), "wake Wörker Punkt p y");
    }

    #[test]
    fn t62_url_www() {
        assert_eq!(
            norm("https://www.example.com/docs/start"),
            "w w w Punkt example Punkt com Schrägstrich docs Schrägstrich start"
        );
    }

    #[test]
    fn t63_url_in_sentence() {
        assert_eq!(
            norm("Mehr unter https://www.example.com/docs/start."),
            "Mehr unter w w w Punkt example Punkt com Schrägstrich docs Schrägstrich start."
        );
    }

    #[test]
    fn t64_markdown_bold() {
        assert_eq!(norm("**FERRUM JARVIS** ist aktiv."), "FERRUM JARVIS ist aktiv.");
    }

    #[test]
    fn t65_markdown_link_label() {
        assert_eq!(
            norm("Siehe [Doku](https://example.com/handbuch)."),
            "Siehe Doku."
        );
    }

    #[test]
    fn t66_citation_dropped() {
        assert_eq!(
            norm("GPU-Temperatur: 64 °C (1076 ms) [Ferrum Core · J04SIG2 · normal]"),
            "G P U-Temperatur: vierundsechzig Grad Celsius (eintausendsechsundsiebzig Millisekunden)"
        );
    }

    #[test]
    fn t67_markdown_heading_list_code() {
        assert_eq!(
            norm("# Status\n- CPU: 14,7 %\n- GPU: 53 °C\n```\ncode\n```"),
            "Status C P U: vierzehn Komma sieben Prozent G P U: dreiundfünfzig Grad Celsius"
        );
    }

    #[test]
    fn t68_markdown_image_removed() {
        assert_eq!(norm("Text ![Bild](https://example.com/a.png) Ende"), "Text Ende");
    }

    #[test]
    fn t69_dictionary_general_nvidia_geforce() {
        assert_eq!(norm("NVIDIA GeForce RTX"), "Envidia Gie Force R T X");
    }

    #[test]
    fn t70_dictionary_acronyms() {
        assert_eq!(norm("CPU GPU VRAM"), "C P U G P U Vau Ramm");
    }

    #[test]
    fn t71_dictionary_github() {
        assert_eq!(norm("GitHub"), "Git Hub");
        assert_eq!(norm("Git"), "Gitt");
    }

    #[test]
    fn t72_dictionary_english_terms() {
        assert_eq!(norm("Streaming Worker Token Cache"), "Strihming Wörker Touken Käsch");
        assert_eq!(norm("Update Download Server Router"), "Apdeit Daunloud Sörver Rauter");
    }

    #[test]
    fn t73_dictionary_ollama_qwen() {
        assert_eq!(norm("Ollama und Qwen"), "Ollama und Kwen");
    }

    #[test]
    fn t74_dictionary_boundary_parameter() {
        assert_eq!(norm("Parameter"), "Parameter");
        assert_eq!(norm("Programm"), "Programm");
    }

    #[test]
    fn t75_dictionary_pocket_gigabyte() {
        assert_eq!(norm_engine("32 GB", "pocket"), "zweiunddreißig Gigabait");
        assert_eq!(norm_engine("Gigabyte", "pocket"), "Gigabait");
    }

    #[test]
    fn t76_dictionary_piper_gigabyte() {
        assert_eq!(norm_engine("32 GB", "piper"), "zweiunddreißig Gigabyte");
        assert_eq!(norm_engine("32 GB", "general"), "zweiunddreißig Gigabyte");
    }

    #[test]
    fn t77_dictionary_qwen_alpha_digit() {
        assert_eq!(norm("Qwen3"), "Kwen drei");
    }

    #[test]
    fn t78_dictionary_case_insensitive() {
        assert_eq!(norm("nvidia"), "Envidia");
        assert_eq!(norm("github"), "Git Hub");
    }

    #[test]
    fn t79_dictionary_load_missing_uses_builtin() {
        let d = PronDictionary::load(Path::new("does-not-exist-v05b.json"));
        assert_eq!(d.lookup("CPU", "general").as_deref(), Some("C P U"));
        assert_eq!(d.lookup("Gigabyte", "pocket").as_deref(), Some("Gigabait"));
    }

    #[test]
    fn t80_dictionary_load_merges_file() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("ferrum-dict-test-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"general":{"Ferrum":"Ferrrum","CPU":"Zeh P Eh"},"engines":{"pocket":{"Gigabyte":"Gigabeit"}}}"#,
        )
        .unwrap();
        let d = PronDictionary::load(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(d.lookup("Ferrum", "general").as_deref(), Some("Ferrrum"));
        assert_eq!(d.lookup("CPU", "general").as_deref(), Some("Zeh P Eh"));
        assert_eq!(d.lookup("Gigabyte", "pocket").as_deref(), Some("Gigabeit"));
        assert_eq!(d.lookup("Gigabyte", "piper").as_deref(), None);
        assert_eq!(normalize_spoken("CPU", "pocket", &d), "Zeh P Eh");
    }

    #[test]
    fn t81_streaming_holds_time() {
        let mut s = StreamingNormalizer::new("general", dict());
        assert_eq!(s.push("Es ist 14:"), "Es ist ");
        assert_eq!(s.push("30 Uhr und "), "vierzehn Uhr dreißig und ");
        assert_eq!(s.flush(), "");
    }

    #[test]
    fn t82_streaming_holds_number_unit() {
        let mut s = StreamingNormalizer::new("general", dict());
        assert_eq!(s.push("Temperatur 54"), "Temperatur ");
        assert_eq!(s.push(" °"), "");
        assert_eq!(s.push("C und "), "vierundfünfzig Grad Celsius und ");
        assert_eq!(s.flush(), "");
    }

    #[test]
    fn t83_streaming_holds_version() {
        let mut s = StreamingNormalizer::new("general", dict());
        assert_eq!(s.push("Aktuell ist v1."), "Aktuell ist ");
        assert_eq!(s.push("2.3 aktiv. "), "Version eins Punkt zwei Punkt drei aktiv. ");
        assert_eq!(s.flush(), "");
    }

    #[test]
    fn t84_streaming_holds_model_prefix() {
        let mut s = StreamingNormalizer::new("general", dict());
        assert_eq!(s.push("Die RTX 3"), "Die ");
        assert_eq!(s.push("080 läuft "), "R T X dreißig achtzig läuft ");
        assert_eq!(s.flush(), "");
    }

    #[test]
    fn t85_streaming_emits_on_whitespace() {
        let mut s = StreamingNormalizer::new("general", dict());
        assert_eq!(s.push("Hallo Welt "), "Hallo Welt ");
        assert_eq!(s.flush(), "");
    }

    #[test]
    fn t86_streaming_split_dictionary_word() {
        let mut s = StreamingNormalizer::new("general", dict());
        assert_eq!(s.push("Das Strea"), "Das ");
        assert_eq!(s.push("ming läuft "), "Strihming läuft ");
        assert_eq!(s.flush(), "");
    }

    #[test]
    fn t87_streaming_flush_remaining() {
        let mut s = StreamingNormalizer::new("general", dict());
        assert_eq!(s.push("Ende"), "");
        assert_eq!(s.flush(), "Ende");
        assert_eq!(s.flush(), "");
    }

    fn assert_stream_matches(full: &str, chunks: &[&str], engine: &str) {
        let mut s = StreamingNormalizer::new(engine, dict());
        let mut concat = String::new();
        for chunk in chunks {
            concat.push_str(&s.push(chunk));
        }
        concat.push_str(&s.flush());
        let expected = normalize_spoken(full, engine, &dict());
        assert_eq!(collapse_ws(&concat), collapse_ws(&expected), "full={full}");
    }

    #[test]
    fn t88_streaming_concat_matches_full_1() {
        let full = "Es ist 14:30 Uhr und die RTX 3080 läuft mit 54 °C.";
        assert_stream_matches(
            full,
            &["Es ist 14:", "30 Uhr und die RTX 3", "080 läuft mit 54", " °C."],
            "general",
        );
    }

    #[test]
    fn t89_streaming_concat_matches_full_2() {
        let full = "Die Temperatur beträgt -5 °C bei 14,7 % Last.";
        assert_stream_matches(
            full,
            &["Die Temperatur beträgt -", "5 °C bei 14,", "7 % Last."],
            "general",
        );
    }

    #[test]
    fn t90_streaming_concat_matches_full_3() {
        let full = "Aktuell ist v1.2.3 aktiv, der Takt liegt bei 2,75 GHz.";
        assert_stream_matches(
            full,
            &["Aktuell ist v1.", "2.3 aktiv, der Takt ", "liegt bei 2,75 ", "GHz."],
            "general",
        );
    }

    #[test]
    fn t91_streaming_concat_matches_full_4() {
        let full = "Der Preis ist 149,99 € und 32 GB VRAM.";
        assert_stream_matches(
            full,
            &["Der Preis ist 149,", "99 € und 32 ", "GB VRAM."],
            "pocket",
        );
    }

    #[test]
    fn t92_streaming_concat_matches_full_5() {
        let full = "Hallo! Die CPU ist kühl. Alles läuft.";
        assert_stream_matches(full, &["Hallo! Die CPU ", "ist kühl. Alles ", "läuft."], "general");
    }

    #[test]
    fn t93_streaming_dictionary_split_word_pocket() {
        let mut s = StreamingNormalizer::new("pocket", dict());
        assert_eq!(s.push("Das Giga"), "Das ");
        assert_eq!(s.push("byte ist "), "Gigabait ist ");
        assert_eq!(s.flush(), "");
    }

    #[test]
    fn t94_streaming_sentence_punctuation_safe() {
        let mut s = StreamingNormalizer::new("general", dict());
        assert_eq!(s.push("Fertig!"), "Fertig!");
        assert_eq!(s.flush(), "");
    }

    #[test]
    fn t95_streaming_abbreviation_held() {
        let mut s = StreamingNormalizer::new("general", dict());
        assert_eq!(s.push("Das ist z. "), "Das ist ");
        assert_eq!(s.push("B. richtig. "), "zum Beispiel richtig. ");
        assert_eq!(s.flush(), "");
    }

    #[test]
    fn t96_regression_version_not_decimal() {
        assert_eq!(norm("1.2.3"), "eins Punkt zwei Punkt drei");
        assert_eq!(norm("v0.0.1"), "Version null Punkt null Punkt eins");
    }

    #[test]
    fn t97_regression_word_untouched_ram() {
        assert_eq!(norm("Drama und Rahmen"), "Drama und Rahmen");
    }

    #[test]
    fn t98_sentence_mixed_technical() {
        assert_eq!(
            norm("Die RTX 3080 läuft mit 53 °C, 14,7 % Last, 4,67 GHz und 1850 RPM."),
            "Die R T X dreißig achtzig läuft mit dreiundfünfzig Grad Celsius, vierzehn Komma sieben Prozent Last, vier Komma sechs sieben Gigahertz und achtzehnhundertfünfzig Umdrehungen pro Minute."
        );
    }

    #[test]
    fn t99_sentence_greeting_unchanged() {
        assert_eq!(norm("Guten Abend, Owner."), "Guten Abend, Owner.");
    }

    #[test]
    fn t100_parentheses_numbers() {
        assert_eq!(norm("Temperatur (53 °C) und Last (14,7 %)."), "Temperatur (dreiundfünfzig Grad Celsius) und Last (vierzehn Komma sieben Prozent).");
    }

    #[test]
    fn t101_whitespace_collapsed() {
        assert_eq!(norm("  Hallo   Welt  "), "Hallo Welt");
    }

    #[test]
    fn t102_time_in_sentence() {
        assert_eq!(norm("Es ist 14:30 Uhr."), "Es ist vierzehn Uhr dreißig.");
        assert_eq!(norm("Treffen um 08:00."), "Treffen um acht Uhr.");
    }

    #[test]
    fn t103_negative_percent() {
        assert_eq!(norm("-0,5 %"), "minus null Komma fünf Prozent");
    }

    #[test]
    fn t104_version_untouched_by_dictionary() {
        assert_eq!(norm("v1.2.3"), "Version eins Punkt zwei Punkt drei");
    }

    #[test]
    fn t105_thousand_separator_currency() {
        assert_eq!(
            norm("1.299,00 €"),
            "eintausendzweihundertneunundneunzig Euro"
        );
    }

    #[test]
    fn t107_version_word_not_duplicated() {
        assert_eq!(norm("Version v1.2.3"), "Version eins Punkt zwei Punkt drei");
        assert_eq!(norm("Version 2.0.1."), "Version zwei Punkt null Punkt eins.");
        assert_eq!(norm("Aktuell ist v1.2.3."), "Aktuell ist Version eins Punkt zwei Punkt drei.");
        assert_eq!(
            norm("Version v1.2.3 ist aktiv."),
            "Version eins Punkt zwei Punkt drei ist aktiv."
        );
    }

    #[test]
    fn t107_hf03_general_updates_and_e05() {
        assert_eq!(norm("Die Updates sind da."), "Die Apdeits sind da.");
        assert_eq!(norm("Update und Updates"), "Apdeit und Apdeits");
        assert_eq!(norm("Phase E05 Cognitive Evolution"), "Phase E null fünf Cognitive Evolution");
    }

    #[test]
    fn t108_hf03_pocket_pronunciation_overrides() {
        assert_eq!(
            norm_engine("Computer und Updates", "pocket"),
            "Komputer und Apdeits"
        );
        assert_eq!(
            norm_engine("FERRUM Evolution in Phase E05 Cognitive Evolution", "pocket"),
            "Ferrum Evolution in Phase E null fünf Kognitive Evolution"
        );
        assert_eq!(norm_engine("Der Refresh läuft.", "pocket"), "Der Riefräsch läuft.");
        assert_eq!(norm_engine("Der Computer läuft.", "piper"), "Der Computer läuft.");
        assert_eq!(norm_engine("Der Computer läuft.", "general"), "Der Computer läuft.");
    }

    #[test]
    fn t106_shipped_dictionary_matches_builtin() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("config")
            .join("speech-dictionary.json");
        let loaded = PronDictionary::load(&path);
        let builtin = PronDictionary::builtin();
        for (term, spoken) in &builtin.general {
            assert_eq!(
                loaded.lookup(term, "general").as_deref(),
                Some(spoken.as_str()),
                "general dictionary entry {term}"
            );
        }
        assert_eq!(loaded.lookup("Gigabyte", "pocket").as_deref(), Some("Gigabait"));
        assert_eq!(loaded.lookup("Gigabyte", "piper"), None);
        assert_eq!(loaded.lookup("Updates", "general").as_deref(), Some("Apdeits"));
        assert_eq!(loaded.lookup("Computer", "pocket").as_deref(), Some("Komputer"));
        assert_eq!(loaded.lookup("Computer", "piper"), None);
        assert_eq!(loaded.general.len(), builtin.general.len());
        assert_eq!(normalize_spoken("32 GB", "pocket", &loaded), "zweiunddreißig Gigabait");
        assert_eq!(normalize_spoken("32 GB", "piper", &loaded), "zweiunddreißig Gigabyte");
    }
}
