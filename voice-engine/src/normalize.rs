//! German text normalization for speech synthesis (FERRUM Voice Engine V03).
//!
//! Screen text and spoken text are separate representations: the UI/brain may
//! show "RTX 3080 · 53 °C · 14,7 % · 4,67 GHz · 1850 RPM · 0.0.1.3 · 17:05",
//! while Piper receives "RTX dreißig achtzig, dreiundfünfzig Grad, ...".
//!
//! The normalizer is dependency-free and deterministic. It intentionally
//! leaves plain numbers alone (Piper's own text frontend handles cardinals),
//! and only rewrites cases where the raw text would be mispronounced:
//! units, temperatures, percentages, clock times, dates, version numbers,
//! model designations, URLs, dotted identifiers/extensions and acronyms.

const UNITS: &[(&str, &str)] = &[
    ("°C", "Grad"),
    ("°F", "Grad Fahrenheit"),
    ("°", "Grad"),
    ("%", "Prozent"),
    ("GHz", "Gigahertz"),
    ("MHz", "Megahertz"),
    ("kHz", "Kilohertz"),
    ("Hz", "Hertz"),
    ("RPM", "Umdrehungen pro Minute"),
    ("rpm", "Umdrehungen pro Minute"),
    ("U/min", "Umdrehungen pro Minute"),
    ("GB/s", "Gigabyte pro Sekunde"),
    ("MB/s", "Megabyte pro Sekunde"),
    ("kW", "Kilowatt"),
    ("mW", "Milliwatt"),
    ("W", "Watt"),
    ("mV", "Millivolt"),
    ("V", "Volt"),
    ("mA", "Milliampere"),
    ("A", "Ampere"),
    ("TB", "Terabyte"),
    ("GB", "Gigabyte"),
    ("MB", "Megabyte"),
    ("KB", "Kilobyte"),
    ("ms", "Millisekunden"),
    ("kg", "Kilogramm"),
];

const ACRONYMS: &[(&str, &str)] = &[
    ("VRAM", "Vau Ramm"),
    ("CPU", "C P U"),
    ("GPU", "G P U"),
    ("APU", "A P U"),
    ("NPU", "N P U"),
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
];

const ABBREVIATIONS: &[(&str, &str)] = &[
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
];

const MONTHS: [&str; 12] = [
    "Januar", "Februar", "März", "April", "Mai", "Juni", "Juli", "August", "September",
    "Oktober", "November", "Dezember",
];

/// File extensions that are spelled letter by letter after "Punkt".
const SPELLED_EXTENSIONS: &[&str] = &[
    "toml", "json", "yaml", "yml", "wav", "onnx", "py", "exe", "md", "txt", "log", "rs", "js",
    "mjs", "html", "css", "png", "jpg", "jpeg", "pdf", "zip", "bat", "ps1", "sh", "csv", "xml",
    "ini", "cfg", "dll",
];

/// Model prefixes whose following four-digit number is spoken as two pairs
/// ("RTX 3080" -> "RTX dreißig achtzig").
const MODEL_PREFIXES: &[&str] = &["RTX", "GTX", "RX", "MX", "Arc", "Quadro"];

pub fn normalize_for_speech(input: &str) -> String {
    let stripped = strip_markdown(input);
    let collapsed = collapse_whitespace(&stripped);
    if collapsed.is_empty() {
        return String::new();
    }
    let expanded = expand_abbreviations(&collapsed);
    // Isolate parentheses/brackets so numbers inside them are normalized too.
    let expanded = expanded
        .replace('(', " ( ")
        .replace(')', " ) ")
        .replace('[', " [ ")
        .replace(']', " ] ");
    let mut out_tokens: Vec<String> = Vec::new();
    let tokens: Vec<&str> = expanded.split(' ').collect();
    let mut i = 0;
    let mut prev_model_prefix = false;
    while i < tokens.len() {
        let raw = tokens[i];
        if raw.is_empty() {
            i += 1;
            continue;
        }
        let (core, punct) = split_trailing_punct(raw);
        let lower = core.to_lowercase();
        let is_url = lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("www.");
        if is_url {
            out_tokens.push(format!("{}{}", speak_url(core), punct));
            prev_model_prefix = false;
            i += 1;
            continue;
        }
        if let Some(said) = speak_time(core) {
            out_tokens.push(format!("{}{}", said, punct));
            prev_model_prefix = false;
            i += 1;
            continue;
        }
        // Dates must be checked before versions: 16.12.2026 is a date, not a version.
        if let Some(said) = speak_date(core) {
            out_tokens.push(format!("{}{}", said, punct));
            prev_model_prefix = false;
            i += 1;
            continue;
        }
        if let Some(said) = speak_version_token(core) {
            out_tokens.push(format!("{}{}", said, punct));
            prev_model_prefix = false;
            i += 1;
            continue;
        }
        if let Some((number_raw, unit)) = split_number_with_attached_unit(core) {
            let said = speak_number_with_unit(&number_raw, unit, prev_model_prefix);
            out_tokens.push(format!("{}{}", said, punct));
            prev_model_prefix = false;
            i += 1;
            continue;
        }
        if let Some((neg, int_digits, frac_digits, all_digits)) = parse_plain_number(core) {
            if all_digits && prev_model_prefix && int_digits.len() == 4 && frac_digits.is_none() && !neg {
                let n: u32 = int_digits.parse().unwrap_or(0);
                let high = n / 100;
                let low = n % 100;
                let said = if (10..=99).contains(&high) && low < 100 {
                    if low == 0 {
                        cardinal(high as u64)
                    } else {
                        format!("{} {}", cardinal(high as u64), cardinal(low as u64))
                    }
                } else {
                    cardinal(n as u64)
                };
                out_tokens.push(format!("{}{}", said, punct));
                prev_model_prefix = false;
                i += 1;
                continue;
            }
            // Look ahead for a unit in the next token ("14,7 %").
            if i + 1 < tokens.len() {
                let (next_core, next_punct) = split_trailing_punct(tokens[i + 1]);
                if let Some(unit_rep) = unit_rep(next_core) {
                    let said = speak_number(neg, &int_digits, &frac_digits, Some(next_core), unit_rep);
                    out_tokens.push(format!("{}{}", said, punct));
                    out_tokens.push(next_punct.to_string());
                    prev_model_prefix = false;
                    i += 2;
                    continue;
                }
            }
            out_tokens.push(raw.to_string());
            prev_model_prefix = MODEL_PREFIXES.iter().any(|p| p.eq_ignore_ascii_case(core));
            i += 1;
            continue;
        }
        if let Some(said) = speak_dotted_identifier(core) {
            out_tokens.push(format!("{}{}", said, punct));
            prev_model_prefix = false;
            i += 1;
            continue;
        }
        out_tokens.push(raw.to_string());
        prev_model_prefix = MODEL_PREFIXES.iter().any(|p| p.eq_ignore_ascii_case(core));
        i += 1;
    }
    let mut out = out_tokens.join(" ");
    out = out.replace(" .", ".").replace(" ,", ",").replace(" ;", ";").replace(" :", ":");
    out = out.replace("( ", "(").replace(" )", ")");
    let out = replace_acronyms(&out);
    let out = out.replace("( ", "(").replace(" )", ")").replace("[ ", "[").replace(" ]", "]");
    collapse_whitespace(&out)
}

// ------------------------------------------------------------------ markdown

fn strip_markdown(input: &str) -> String {
    // Markdown links [label](url) -> label; images ![alt](url) -> "".
    let mut text = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '!' && i + 1 < chars.len() && chars[i + 1] == '[' {
            if let Some((_, next)) = parse_bracket_link(&chars, i + 1, true) {
                i = next;
                continue;
            }
        }
        if chars[i] == '[' {
            if let Some((label, next)) = parse_bracket_link(&chars, i, true) {
                text.push_str(&label);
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
        if l.starts_with('>') {
            l.remove(0);
        }
        let l = l.trim().to_string();
        // List markers "- ", "* ", "• ", "1. "
        let mut l = if l.starts_with("- ") || l.starts_with("* ") || l.starts_with("• ") {
            l[2..].trim().to_string()
        } else {
            l
        };
        if let Some(pos) = l.find(". ") {
            if pos > 0 && pos <= 3 && l[..pos].chars().all(|c| c.is_ascii_digit()) {
                l = l[pos + 2..].trim().to_string();
            }
        }
        lines.push(l);
    }
    let mut joined = lines.join(" ");
    for pat in ["**", "__", "`", "*"] {
        joined = joined.replace(pat, "");
    }
    // Markdown tables / separators.
    joined = joined.replace('|', " ");
    joined
}

fn parse_bracket_link(chars: &[char], start: usize, allow_empty: bool) -> Option<(String, usize)> {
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
    if j + 1 >= chars.len() || chars[j + 1] != '(' {
        return None;
    }
    let mut k = j + 2;
    let mut url = String::new();
    while k < chars.len() && chars[k] != ')' {
        url.push(chars[k]);
        k += 1;
    }
    if k >= chars.len() {
        return None;
    }
    if !(url.starts_with("http://") || url.starts_with("https://") || url.starts_with("mailto:") || url.starts_with("www.")) {
        return None;
    }
    if !allow_empty && label.trim().is_empty() {
        return None;
    }
    Some((label, k + 1))
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

// -------------------------------------------------------------- abbreviations

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn replace_ci_word(text: &str, pattern: &str, replacement: &str) -> String {
    let lower_text: Vec<char> = text.chars().collect();
    let lower: String = lower_text.iter().collect::<String>().to_lowercase();
    let pat_lower = pattern.to_lowercase();
    let pat_chars: Vec<char> = pat_lower.chars().collect();
    let chars: Vec<char> = text.chars().collect();
    if pat_chars.is_empty() || chars.len() < pat_chars.len() {
        return text.to_string();
    }
    // The lowercased string may have a different char count for exotic chars;
    // these patterns are ASCII, so length matches for the range we touch.
    let _ = lower;
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let matches = i + pat_chars.len() <= chars.len()
            && chars[i..i + pat_chars.len()]
                .iter()
                .zip(pat_chars.iter())
                .all(|(a, b)| a.to_lowercase().next() == Some(*b));
        if matches {
            let before_ok = i == 0 || !is_word_char(chars[i - 1]);
            let after_idx = i + pat_chars.len();
            let after_ok = after_idx >= chars.len() || !is_word_char(chars[after_idx]);
            if before_ok && after_ok {
                out.push_str(replacement);
                i = after_idx;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn expand_abbreviations(text: &str) -> String {
    let mut out = text.to_string();
    for (pat, replacement) in ABBREVIATIONS {
        out = replace_ci_word(&out, pat, replacement);
    }
    out
}

fn replace_acronyms(text: &str) -> String {
    let mut out = text.to_string();
    for (pat, replacement) in ACRONYMS {
        out = replace_ci_word(&out, pat, replacement);
    }
    out
}

// -------------------------------------------------------------------- numbers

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
    let prefix = if h == 1 { "ein".to_string() } else { cardinal_under_100(h) };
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
    } else {
        // Fall back to digit-by-digit for very large numbers.
        n.to_string()
            .chars()
            .map(|c| cardinal_under_100(c.to_digit(10).unwrap_or(0) as u64))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// 1100..=1999 spoken as "achtzehnhundertfünfzig" (common for RPM and years).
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

/// Parses "-?digits([.,]digits)?" into (negative, int_digits, frac_digits, all_digits_only).
fn parse_plain_number(token: &str) -> Option<(bool, String, Option<String>, bool)> {
    if token.is_empty() {
        return None;
    }
    let mut chars: Vec<char> = token.chars().collect();
    let mut neg = false;
    if chars[0] == '-' || chars[0] == '−' {
        neg = true;
        chars.remove(0);
    }
    if chars.is_empty() {
        return None;
    }
    let mut int_digits = String::new();
    let mut frac: Option<String> = None;
    let mut seen_sep = false;
    for ch in chars {
        if ch.is_ascii_digit() {
            match &mut frac {
                Some(f) => f.push(ch),
                None => int_digits.push(ch),
            }
        } else if (ch == ',' || ch == '.') && !seen_sep && !int_digits.is_empty() {
            seen_sep = true;
            frac = Some(String::new());
        } else {
            return None;
        }
    }
    if int_digits.is_empty() {
        return None;
    }
    if let Some(f) = &frac {
        if f.is_empty() {
            return None;
        }
    }
    let all_digits = frac.is_none();
    Some((neg, int_digits, frac, all_digits))
}

/// Splits "53°C" / "14,7%" / "4,67GHz" into number and attached unit.
fn split_number_with_attached_unit(token: &str) -> Option<(String, &'static str)> {
    // Longest unit suffix first so "MB/s" wins over "MB".
    let mut best: Option<(usize, &'static str)> = None;
    for (unit, _) in UNITS {
        if token.len() > unit.len() && token.ends_with(unit) {
            let take = match best {
                Some((len, _)) if len >= unit.len() => false,
                _ => true,
            };
            if take {
                best = Some((unit.len(), unit));
            }
        }
    }
    let (len, unit) = best?;
    let number_part = &token[..token.len() - len];
    if parse_plain_number(number_part).is_some() {
        Some((number_part.to_string(), unit))
    } else {
        None
    }
}

fn unit_rep(token: &str) -> Option<&'static str> {
    for (unit, spoken) in UNITS {
        if token == *unit {
            return Some(spoken);
        }
    }
    None
}

fn speak_number(
    neg: bool,
    int_digits: &str,
    frac_digits: &Option<String>,
    unit_token: Option<&str>,
    unit_spoken: &str,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if neg {
        parts.push("minus".to_string());
    }
    let leading_zero = int_digits.len() > 1 && int_digits.starts_with('0');
    let int_words = if leading_zero {
        digits_to_words(int_digits)
    } else {
        match int_digits.parse::<u64>() {
            Ok(n) => {
                if unit_token == Some("RPM") || unit_token == Some("rpm") || unit_token == Some("U/min") {
                    cardinal_hundreds(n)
                } else {
                    cardinal(n)
                }
            }
            Err(_) => digits_to_words(int_digits),
        }
    };
    parts.push(int_words);
    if let Some(f) = frac_digits {
        parts.push("Komma".to_string());
        parts.push(digits_to_words(f));
    }
    if !unit_spoken.is_empty() {
        parts.push(unit_spoken.to_string());
    }
    parts.join(" ")
}

fn speak_number_with_unit(number_raw: &str, unit: &str, _prev_model: bool) -> String {
    let Some((neg, int_digits, frac, _)) = parse_plain_number(number_raw) else {
        return format!("{number_raw} {unit}");
    };
    let spoken = unit_rep(unit).unwrap_or(unit);
    speak_number(neg, &int_digits, &frac, Some(unit), spoken)
}

// ----------------------------------------------------------------- versions

fn is_version_token(token: &str) -> bool {
    let body = token.strip_prefix(['v', 'V']).unwrap_or(token);
    let groups: Vec<&str> = body.split('.').collect();
    if groups.len() < 2 {
        return false;
    }
    if !groups.iter().all(|g| !g.is_empty() && g.chars().all(|c| c.is_ascii_digit())) {
        return false;
    }
    if groups.len() >= 3 {
        return true;
    }
    // Two groups: a leading zero ("0.5") or v-prefix marks a version.
    token.starts_with('v') || token.starts_with('V') || groups[0].starts_with('0') && groups[0].len() > 1 || groups[1].starts_with('0') && groups[1].len() > 1
}

fn speak_version_token(token: &str) -> Option<String> {
    if !is_version_token(token) {
        return None;
    }
    let has_v = token.starts_with('v') || token.starts_with('V');
    let body = if has_v { &token[1..] } else { token };
    let groups: Vec<String> = body.split('.').map(digits_to_words).collect();
    let said = groups.join(" Punkt ");
    if has_v {
        Some(format!("Version {said}"))
    } else {
        Some(said)
    }
}

// -------------------------------------------------------------- time / dates

fn speak_time(token: &str) -> Option<String> {
    let (h, m) = token.split_once(':')?;
    if h.is_empty() || m.len() != 2 || !m.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if !h.chars().all(|c| c.is_ascii_digit()) || h.len() > 2 {
        return None;
    }
    let hour: u32 = h.parse().ok()?;
    let minute: u32 = m.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    let hour_words = cardinal(hour as u64);
    if minute == 0 {
        Some(format!("{hour_words} Uhr"))
    } else {
        Some(format!("{hour_words} Uhr {}", cardinal(minute as u64)))
    }
}

fn speak_date(token: &str) -> Option<String> {
    // ISO 2026-12-16
    let iso: Vec<&str> = token.split('-').collect();
    if iso.len() == 3 && iso[0].len() == 4 && iso[1].len() <= 2 && iso[2].len() <= 2
        && iso.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    {
        let year: u32 = iso[0].parse().ok()?;
        let month: u32 = iso[1].parse().ok()?;
        let day: u32 = iso[2].parse().ok()?;
        if (1..=12).contains(&month) && (1..=31).contains(&day) {
            return Some(format!(
                "{} {} {}",
                cardinal(day as u64),
                MONTHS[(month - 1) as usize],
                cardinal(year as u64)
            ));
        }
        return None;
    }
    // German DD.MM.YYYY or DD.MM.
    let has_trailing_dot = token.ends_with('.');
    let body = token.trim_end_matches('.');
    let parts: Vec<&str> = body.split('.').collect();
    if parts.len() != 3 && parts.len() != 2 {
        return None;
    }
    if !parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let month: u32 = parts[1].parse().ok()?;
    if !(1..=31).contains(&day) || !(1..=12).contains(&month) {
        return None;
    }
    if parts.len() == 3 {
        if parts[2].len() != 4 {
            return None;
        }
        let year: u32 = parts[2].parse().ok()?;
        Some(format!(
            "{} {} {}",
            cardinal(day as u64),
            MONTHS[(month - 1) as usize],
            cardinal(year as u64)
        ))
    } else if has_trailing_dot {
        Some(format!("{} {}", cardinal(day as u64), MONTHS[(month - 1) as usize]))
    } else {
        None
    }
}

// ------------------------------------------------------- URLs / identifiers

fn speak_url(token: &str) -> String {
    let mut rest = token;
    for prefix in ["https://", "http://"] {
        if let Some(stripped) = rest.strip_prefix(prefix) {
            rest = stripped;
        }
    }
    let lower = rest.to_lowercase();
    if let Some(stripped) = lower.strip_prefix("www.") {
        let orig_len = rest.len() - stripped.len();
        rest = &rest[orig_len..];
    }
    let mut parts: Vec<String> = Vec::new();
    if lower.starts_with("www.") {
        parts.push("w w w Punkt".to_string());
    }
    let rest_no_query = rest.split(['?', '#']).next().unwrap_or(rest);
    let (host, path) = match rest_no_query.find('/') {
        Some(idx) => (&rest_no_query[..idx], Some(&rest_no_query[idx..])),
        None => (rest_no_query, None),
    };
    let host_words: Vec<String> = host
        .split('.')
        .filter(|s| !s.is_empty())
        .map(|label| {
            // Handle host:port
            let label = label.split(':').next().unwrap_or(label);
            label.to_string()
        })
        .collect();
    let host_said = host_words.join(" Punkt ");
    parts.push(encode_path(&host_said));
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

fn encode_path(host_said: &str) -> String {
    host_said.to_string()
}

fn speak_dotted_identifier(token: &str) -> Option<String> {
    if !token.contains('.') {
        return None;
    }
    // Only identifiers with at least one letter; pure numbers are handled elsewhere.
    if !token.chars().any(|c| c.is_alphabetic()) {
        return None;
    }
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() < 2 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    // Only treat as identifier if the interior segments look like identifier parts.
    if !parts.iter().all(|p| {
        p.chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == ':' || c == '/')
    }) {
        return None;
    }
    let mut said_parts: Vec<String> = Vec::new();
    for (idx, part) in parts.iter().enumerate() {
        let cleaned = part.replace('_', " ").replace('-', " ");
        let is_last = idx + 1 == parts.len();
        if is_last {
            let lower = cleaned.to_lowercase();
            if SPELLED_EXTENSIONS.contains(&lower.as_str()) {
                let spelled = lower
                    .chars()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join(" ");
                said_parts.push(spelled);
                continue;
            }
        }
        said_parts.push(cleaned);
    }
    Some(said_parts.join(" Punkt "))
}

// -------------------------------------------------------------------- helpers

/// Splits trailing sentence punctuation from a token while keeping dots that
/// are followed by alphanumerics (dotted identifiers/versions) intact.
fn split_trailing_punct(token: &str) -> (&str, &str) {
    let chars: Vec<(usize, char)> = token.char_indices().collect();
    let mut end = token.len();
    let mut idx = chars.len();
    while idx > 0 {
        let (byte_pos, ch) = chars[idx - 1];
        if matches!(ch, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '»' | '"') {
            // Keep a dot that is part of a dotted number/identifier (not at end).
            if ch == '.' || ch == ':' || ch == ',' {
                // Only strip if it is truly trailing.
            }
            end = byte_pos;
            idx -= 1;
            // For ")" keep scanning for inner punc like "°C)." handled separately
            if ch == ')' || ch == ']' || ch == '}' {
                // Also strip a trailing dot before the closing bracket.
                continue;
            }
            if ch == '!' || ch == '?' {
                continue;
            }
            break;
        } else {
            break;
        }
    }
    if end == token.len() {
        return (token, "");
    }
    let punct_start = end;
    // Further trailing punctuation after an opening bracket may exist (e.g. ").,").
    let mut full_end = punct_start;
    while full_end < token.len() {
        full_end += token[full_end..].chars().next().map(|c| c.len_utf8()).unwrap_or(0);
    }
    let _ = full_end;
    // For tokens like "Ende." the loop already stripped multiple chars; the
    // stripped suffix is simply token[end..] and core is token[..end].
    (&token[..punct_start], &token[punct_start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mission_examples() {
        assert_eq!(normalize_for_speech("RTX 3080"), "RTX dreißig achtzig");
        assert_eq!(normalize_for_speech("53 °C"), "dreiundfünfzig Grad");
        assert_eq!(normalize_for_speech("14,7 %"), "vierzehn Komma sieben Prozent");
        assert_eq!(normalize_for_speech("4,67 GHz"), "vier Komma sechs sieben Gigahertz");
        assert_eq!(
            normalize_for_speech("1850 RPM"),
            "achtzehnhundertfünfzig Umdrehungen pro Minute"
        );
        assert_eq!(normalize_for_speech("0.0.1.3"), "null Punkt null Punkt eins Punkt drei");
        assert_eq!(normalize_for_speech("17:05"), "siebzehn Uhr fünf");
    }

    #[test]
    fn mission_examples_in_sentences_with_punctuation() {
        assert_eq!(
            normalize_for_speech("Die RTX 3080 läuft mit 53 °C bei 14,7 % Last und 1850 RPM."),
            "Die RTX dreißig achtzig läuft mit dreiundfünfzig Grad bei vierzehn Komma sieben Prozent Last und achtzehnhundertfünfzig Umdrehungen pro Minute."
        );
        assert_eq!(
            normalize_for_speech("Version 0.0.1.3 ist aktiv, Uhrzeit 17:05."),
            "Version null Punkt null Punkt eins Punkt drei ist aktiv, Uhrzeit siebzehn Uhr fünf."
        );
        assert_eq!(
            normalize_for_speech("Takt: 4,67 GHz, Temperatur 53°C, Lüfter 1850 RPM."),
            "Takt: vier Komma sechs sieben Gigahertz, Temperatur dreiundfünfzig Grad, Lüfter achtzehnhundertfünfzig Umdrehungen pro Minute."
        );
    }

    #[test]
    fn attached_units_percent_and_minus() {
        assert_eq!(normalize_for_speech("14,7%"), "vierzehn Komma sieben Prozent");
        assert_eq!(normalize_for_speech("-5 °C"), "minus fünf Grad");
        assert_eq!(normalize_for_speech("72 °F"), "zweiundsiebzig Grad Fahrenheit");
        assert_eq!(normalize_for_speech("16 GB VRAM"), "sechzehn Gigabyte Vau Ramm");
        assert_eq!(normalize_for_speech("8 GB"), "acht Gigabyte");
        assert_eq!(normalize_for_speech("16000 MB"), "sechzehntausend Megabyte");
    }

    #[test]
    fn acronyms_and_brand_names() {
        assert_eq!(
            normalize_for_speech("CPU und GPU teilen sich den RAM, die NVIDIA GeForce und Intel CPU."),
            "C P U und G P U teilen sich den RAM, die NVIDIA GeForce und Intel C P U."
        );
        assert_eq!(normalize_for_speech("FERRUM und JARVIS sind aktiv."), "FERRUM und JARVIS sind aktiv.");
        assert_eq!(normalize_for_speech("VRAM-Auslastung"), "Vau Ramm-Auslastung");
    }

    #[test]
    fn clock_times() {
        assert_eq!(normalize_for_speech("17:00"), "siebzehn Uhr");
        assert_eq!(normalize_for_speech("9:05"), "neun Uhr fünf");
        assert_eq!(normalize_for_speech("23:59"), "dreiundzwanzig Uhr neunundfünfzig");
        // Ratios are not clock times.
        assert_eq!(normalize_for_speech("16:9"), "16:9");
        assert_eq!(normalize_for_speech("25:61"), "25:61");
    }

    #[test]
    fn dates() {
        assert_eq!(
            normalize_for_speech("16.12.2026"),
            "sechzehn Dezember zweitausendsechsundzwanzig"
        );
        assert_eq!(normalize_for_speech("2026-12-16"), "sechzehn Dezember zweitausendsechsundzwanzig");
        assert_eq!(normalize_for_speech("1.5.2025"), "eins Mai zweitausendfünfundzwanzig");
    }

    #[test]
    fn versions_and_identifiers() {
        assert_eq!(normalize_for_speech("v1.2.3"), "Version eins Punkt zwei Punkt drei");
        assert_eq!(normalize_for_speech("Version 2.0.1."), "Version zwei Punkt null Punkt eins.");
        assert_eq!(normalize_for_speech("config.toml"), "config Punkt t o m l");
        assert_eq!(normalize_for_speech("wake_worker.py"), "wake worker Punkt p y");
        assert_eq!(normalize_for_speech("Schau in die Datei config.toml rein."), "Schau in die Datei config Punkt t o m l rein.");
    }

    #[test]
    fn urls_and_markdown() {
        assert_eq!(
            normalize_for_speech("Mehr unter https://www.example.com/docs/start."),
            "Mehr unter w w w Punkt example Punkt com Schrägstrich docs Schrägstrich start."
        );
        assert_eq!(
            normalize_for_speech("**FERRUM** ist aktiv, siehe [Doku](https://example.com/handbuch)."),
            "FERRUM ist aktiv, siehe Doku."
        );
        assert_eq!(
            normalize_for_speech("# Status\n- CPU: 14,7 %\n- GPU: 53 °C\n```\ncode\n```"),
            "Status C P U: vierzehn Komma sieben Prozent G P U: dreiundfünfzig Grad"
        );
    }

    #[test]
    fn abbreviations() {
        assert_eq!(
            normalize_for_speech("z.B. die CPU bzw. GPU, ca. 53 °C usw."),
            "zum Beispiel die C P U beziehungsweise G P U, circa dreiundfünfzig Grad und so weiter"
        );
        assert_eq!(
            normalize_for_speech("Temperatur (53 °C) und Last (14,7 %)."),
            "Temperatur (dreiundfünfzig Grad) und Last (vierzehn Komma sieben Prozent)."
        );
    }

    #[test]
    fn cardinals_are_correct() {
        assert_eq!(cardinal(0), "null");
        assert_eq!(cardinal(1), "eins");
        assert_eq!(cardinal(21), "einundzwanzig");
        assert_eq!(cardinal(53), "dreiundfünfzig");
        assert_eq!(cardinal(100), "einhundert");
        assert_eq!(cardinal(101), "einhunderteins");
        assert_eq!(cardinal(1850), "eintausendachthundertfünfzig");
        assert_eq!(cardinal_hundreds(1850), "achtzehnhundertfünfzig");
        assert_eq!(cardinal(2026), "zweitausendsechsundzwanzig");
        assert_eq!(cardinal_hundreds(1100), "elfhundert");
        assert_eq!(cardinal_hundreds(2000), "zweitausend");
    }
}
