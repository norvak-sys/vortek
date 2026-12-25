//! Conservative post-processing of recognized speech: spoken model numbers, distinctive
//! technical terms and fused prepositions. Anything ambiguous stays as recognized.

use serde::Deserialize;
use std::sync::OnceLock;

#[derive(Debug, Deserialize)]
struct Term {
    term: String,
    #[serde(rename = "maxDistance")]
    max_distance: usize,
}

#[derive(Debug, Deserialize)]
struct Terms {
    terms: Vec<Term>,
    #[serde(rename = "compoundTerms")]
    compound_terms: Vec<String>,
    #[serde(rename = "compoundPrefixes")]
    compound_prefixes: Vec<String>,
    #[serde(rename = "seriesTerms")]
    series_terms: Vec<String>,
}

fn terms() -> &'static Terms {
    static TERMS: OnceLock<Terms> = OnceLock::new();
    TERMS.get_or_init(|| {
        serde_json::from_str(include_str!("../config/stt-terms.json"))
            .expect("config/stt-terms.json is part of the build")
    })
}

/// One word with the punctuation around it.
struct Token {
    lead: String,
    core: String,
    trail: String,
}

fn tokenize(text: &str) -> Vec<Token> {
    text.split_whitespace()
        .map(|raw| {
            let start = raw.find(|c: char| c.is_alphanumeric()).unwrap_or(raw.len());
            let end = raw
                .char_indices()
                .rev()
                .find(|(_, c)| c.is_alphanumeric())
                .map(|(i, c)| i + c.len_utf8())
                .unwrap_or(start);
            Token {
                lead: raw[..start].to_string(),
                core: raw[start..end].to_string(),
                trail: raw[end..].to_string(),
            }
        })
        .collect()
}

fn join(tokens: &[Token]) -> String {
    tokens
        .iter()
        .map(|t| format!("{}{}{}", t.lead, t.core, t.trail))
        .collect::<Vec<_>>()
        .join(" ")
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = previous + usize::from(ca != *cb);
            previous = row[j + 1];
            row[j + 1] = cost.min(row[j] + 1).min(row[j + 1] + 1);
        }
    }
    row[b.len()]
}

fn skeleton(word: &str) -> String {
    word.chars()
        .filter(|c| !"aeiouäöüy".contains(*c))
        .collect()
}

fn matching_term(word: &str) -> Option<&'static str> {
    let lower = word.to_lowercase();
    terms().terms.iter().find_map(|entry| {
        let term = entry.term.to_lowercase();
        // Correct spelling and German inflections ("Grafikkarten") are left alone.
        let inflected = ["", "n", "s", "en"]
            .iter()
            .any(|suffix| lower == format!("{term}{suffix}"));
        let close = lower.chars().count() >= 6
            && skeleton(&lower) == skeleton(&term)
            && distance(&lower, &term) <= entry.max_distance;
        (!inflected && close).then_some(entry.term.as_str())
    })
}

/// German number words from ten to ninety-nine.
fn two_digits(word: &str) -> Option<u32> {
    const UNITS: [(&str, u32); 9] = [
        ("ein", 1), ("zwei", 2), ("drei", 3), ("vier", 4), ("fünf", 5),
        ("sechs", 6), ("sieben", 7), ("acht", 8), ("neun", 9),
    ];
    const TENS: [(&str, u32); 8] = [
        ("zwanzig", 20), ("dreißig", 30), ("vierzig", 40), ("fünfzig", 50),
        ("sechzig", 60), ("siebzig", 70), ("achtzig", 80), ("neunzig", 90),
    ];
    const TEENS: [(&str, u32); 10] = [
        ("zehn", 10), ("elf", 11), ("zwölf", 12), ("dreizehn", 13), ("vierzehn", 14),
        ("fünfzehn", 15), ("sechzehn", 16), ("siebzehn", 17), ("achtzehn", 18), ("neunzehn", 19),
    ];
    let word = word.to_lowercase();
    if let Some((_, value)) = TEENS.iter().chain(TENS.iter()).find(|(w, _)| *w == word) {
        return Some(*value);
    }
    let (unit, ten) = word.split_once("und")?;
    let unit = UNITS.iter().find(|(w, _)| *w == unit)?.1;
    let ten = TENS.iter().find(|(w, _)| *w == ten)?.1;
    Some(ten + unit)
}

fn is_series(word: &str) -> bool {
    let word = word.to_lowercase();
    terms().series_terms.iter().any(|s| *s == word)
}

/// "dreißig, achtzig" -> "3080", only shortly after a hardware series name.
fn join_model_numbers(tokens: &mut Vec<Token>) {
    let mut i = 0;
    while i + 1 < tokens.len() {
        let in_context = tokens[i.saturating_sub(3)..i].iter().any(|t| is_series(&t.core));
        let second = tokens[i + 1].core.to_lowercase();
        let value = two_digits(&tokens[i].core).and_then(|first| match two_digits(&second) {
            Some(rest) => Some(first * 100 + rest),
            None => matches!(second.as_str(), "hundert" | "hunderte").then_some(first * 100),
        });
        if let (true, Some(value)) = (in_context, value) {
            let next = tokens.remove(i + 1);
            tokens[i].core = value.to_string();
            tokens[i].trail = next.trail;
        }
        i += 1;
    }
}

fn split_compound(token: &Token) -> Option<(String, &'static str)> {
    let lower = token.core.to_lowercase();
    let lists = terms();
    lists.compound_prefixes.iter().find_map(|prefix| {
        let rest = lower.strip_prefix(prefix.as_str())?;
        let term = lists.compound_terms.iter().find(|t| t.to_lowercase() == rest)?;
        let head: String = token.core.chars().take(prefix.chars().count()).collect();
        Some((head, term.as_str()))
    })
}

/// Returns the corrected transcript, or `None` when nothing was unambiguous.
pub fn normalize(text: &str) -> Option<String> {
    let mut tokens = tokenize(text);
    let mut i = 0;
    while i < tokens.len() {
        if let Some(term) = matching_term(&tokens[i].core) {
            tokens[i].core = term.to_string();
        } else if let Some((head, term)) = split_compound(&tokens[i]) {
            let trail = std::mem::take(&mut tokens[i].trail);
            tokens[i].core = head;
            tokens.insert(i + 1, Token { lead: String::new(), core: term.to_string(), trail });
            i += 1;
        }
        i += 1;
    }
    join_model_numbers(&mut tokens);
    let result = join(&tokens);
    (result != text).then_some(result)
}

/// A single word close to "Stopp" right after an interruption is likely the stop command,
/// but it may also be a real word: ask instead of guessing.
pub fn unclear_stop(text: &str) -> Option<String> {
    let tokens = tokenize(text);
    let [token] = tokens.as_slice() else {
        return None;
    };
    let word = token.core.to_lowercase();
    let near = word.starts_with("st")
        && (4..=5).contains(&word.chars().count())
        && word != "stop"
        && word != "stopp"
        && distance(&word, "stopp") <= 3;
    near.then(|| format!("Ich habe „{}“ verstanden. Meintest du Stopp?", token.core))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrects_the_observed_live_transcripts() {
        assert_eq!(
            normalize("Ich habe eine Enevidia dreißig, achtzig.").as_deref(),
            Some("Ich habe eine NVIDIA 3080.")
        );
        assert_eq!(
            normalize("Ich habe eine Envide dreißig, achtzig.").as_deref(),
            Some("Ich habe eine NVIDIA 3080.")
        );
        assert_eq!(
            normalize("Erzähl mir was überrust").as_deref(),
            Some("Erzähl mir was über Rust")
        );
        assert_eq!(
            normalize("Meine Grafikkarta ist laut.").as_deref(),
            Some("Meine Grafikkarte ist laut.")
        );
        assert_eq!(
            normalize("Eine RTX vierzig neunzig und ein Ryzen achtundsiebzig hundert").as_deref(),
            Some("Eine RTX 4090 und ein Ryzen 7800")
        );
    }

    #[test]
    fn leaves_ordinary_german_alone() {
        for text in [
            "Er ist über den Rasen gelaufen.",
            "Ich bin überrascht, wie der Rest läuft.",
            "Er wird dreißig, achtzig wäre zu alt.",
            "Zwei Grafikkarten und viele Reisen.",
            "Welche Programmiersprache habe ich gerade erwähnt?",
            "Ich will nach Rom und mache Rast.",
            "Der Dicker ist mit dem Auto in die Stadt.",
        ] {
            assert_eq!(normalize(text), None, "{text}");
        }
    }

    #[test]
    fn asks_only_for_single_words_close_to_stop() {
        assert!(unclear_stop("Stand.").is_some());
        assert!(unclear_stop("starb").is_some());
        for text in ["Stopp.", "Stop", "Ja", "Status", "Stand der Dinge?"] {
            assert!(unclear_stop(text).is_none(), "{text}");
        }
    }
}
