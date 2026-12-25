//! Lightweight, deterministic routing policy for LOCAL, HYBRID and CLOUD modes.
//!
//! The policy never calls a separate model to make a routing decision. It
//! uses only local heuristics over the request text plus provider metadata
//! (class, key availability, health/latency class). It does not change the
//! request messages, so conversation context stays unified for every provider.
//!
//! Safety defaults:
//! - sensitive content, personal data and local system commands stay local;
//! - unclassified requests (empty content, unknown roles, no user message) are
//!   fail-closed and stay local, never cloud;
//! - unknown provider health is fail-closed (`Unavailable`);
//! - cloud providers are never added to a local-only candidate list, so a
//!   local failure can never fall back to the cloud;
//! - cloud use in HYBRID/CLOUD requires explicit mode opt-in (`cloud_opt_in`);
//! - cloud transfer additionally requires explicit per-request data sharing
//!   consent (`allow_cloud_context = true`), separate from `cloud_opt_in`;
//! - CLOUD mode refuses sensitive or unclassified content instead of answering
//!   it elsewhere;
//! - cloud use in HYBRID is automatic only for complex, non-sensitive turns,
//!   judged per turn ([`assess_turn`]), never by history or length alone
//!   with a configured cloud provider that is Healthy or Slow.

use crate::{
    config::{ProviderSpec, RoutingMode},
    types::Message,
};

pub const COMPLEXITY_COMPLEX_MIN_CHARS: usize = 600;

const SENSITIVE_MARKERS: &[&str] = &[
    "passwort",
    "password",
    "secret",
    "geheim",
    "api-key",
    "api key",
    "api_key",
    "apikey",
    "access token",
    "auth token",
    "api token",
    "bearer token",
    "token:",
    "token=",
    "schlüssel",
    "schluessel",
    "credential",
    "zugangsdaten",
    "private key",
    "privater schlüssel",
    "privater schluessel",
    "iban",
    "kreditkarte",
    "credit card",
    "gesundheit",
    "diagnose",
    "arzt",
    "patient",
    "vertraulich",
    "confidential",
    "personenbezogen",
    "personal data",
    "wohnadresse",
    "anschrift",
    "wohnort",
    "telefonnummer",
    "telefon",
    "handynummer",
    "email",
    "e-mail",
    "geburtsdatum",
    "geburtstag",
    "steuer-id",
    "steuernummer",
    "sozialversicherung",
    "versicherungsnummer",
    "rentenversicherung",
    "kontonummer",
    "bankverbindung",
    "kundennummer",
    "rechnungsnummer",
    "personalausweis",
    "ausweisnummer",
    "gehaltsabrechnung",
    "gehalt",
    "lohnabrechnung",
    "entgelt",
    "bewerbung",
    "lebenslauf",
    "mitarbeiterakte",
    "straftat",
    "therapie",
    "befund",
    "medikament",
    "religion",
    "gewerkschaft",
    "politische",
    "intim",
    "sexual",
    "standortdaten",
    "mein standort",
    "gps-",
    "vertrag",
    "nvapi-",
    "sk-",
    "bearer ",
];

const LOCAL_SYSTEM_SUBSTRINGS: &[&str] = &[
    "powershell",
    "cmd.exe",
    "bash",
    "terminal",
    "get-process",
    "start-process",
    "stop-process",
    "taskkill",
    "tasklist",
    "schtasks",
    "robocopy",
    "netstat",
    "systemctl",
    "regedit",
    "ipconfig",
    "fan control",
    "c:\\",
    "c:/",
    "~/",
    "\\\\",
];

const LOCAL_SYSTEM_WORDS: &[&str] = &[
    "cmd",
    "shell",
    "wsl",
    "ssh",
    "scp",
    "curl",
    "wget",
    "befehl",
    "kommando",
    "command",
    "prozess",
    "process",
    "registry",
    "dienst",
    "service",
    "lüfter",
    "luefter",
    "fan",
    "temperatur",
    "temperature",
    "cpu",
    "gpu",
    "grafikkarte",
    "ram",
    "vram",
    "arbeitsspeicher",
    "hardware",
    "auslastung",
    "system",
    "systemstatus",
    "systemzustand",
    "netzwerk",
    "festplatte",
    "datenträger",
    "laufwerk",
    "partition",
    "treiber",
    "driver",
    "bios",
    "firmware",
    "overclock",
    "übertakten",
    "uebertakten",
    "shutdown",
    "neustart",
    "reboot",
    "installiere",
    "deinstalliere",
    "firewall",
    "dns",
    "proxy",
    "fenster",
    "helligkeit",
    "brightness",
    "lautstärke",
    "volume",
    "energie",
    "verbrauch",
];

/// Words that ask for real analytical or creative work.
const STRONG_MARKERS: &[&str] = &[
    "analysiere", "analyse", "vergleiche", "vergleich", "recherche", "recherchiere",
    "implementiere", "programmiere", "programmierung", "refactor", "debug", "optimiere",
    "architektur", "strategie", "bewerte", "berechne", "entwirf", "entwurf", "detailliert",
    "detailed", "detail", "ausführlich", "ausfuehrlich", "vertiefe", "vertiefen", "beweise",
    "herleiten", "übersetze", "uebersetze", "translate",
];
/// Words that only mean depth when nothing asks for a brief answer.
const WEAK_MARKERS: &[&str] = &[
    "code", "bericht", "report", "zusammenfassung", "summary", "plane", "plan", "erkläre",
    "erklaere",
];
const BRIEF_CUES: &[&str] = &[
    "kurz", "kurze", "kurzen", "knapp", "einfach", "einfacher", "kürzer", "kuerzer", "nochmal",
    "wiederhole", "satz",
];
/// Questions about a named person, work or date. The small local model invents
/// such facts, so they are cloud candidates; consent and content rules still apply.
const KNOWLEDGE_OPENINGS: &[&str] = &[
    "wann wurde ", "wann ist ", "wer ist ", "wer war ", "wer hat ", "von wem ",
    "in welchem jahr ", "worum geht es in ", "was weißt du über ", "erzähl mir was über ",
    "erzähl mir etwas über ", "kennst du ",
];
/// Words that point at something said earlier.
const REFERENCE_CUES: &[&str] = &[
    "und", "das", "dies", "diese", "diesen", "dieser", "davon", "dazu", "damit", "darüber",
    "darueber", "dabei", "dagegen", "daraus", "genauer", "weiter", "oben", "vorhin", "warum",
    "wieso", "weshalb", "letzte", "letzten", "ersten", "zweite", "zweiten", "es",
];
const SHORT_TURN_WORDS: usize = 3;
const REFERENTIAL_TURN_WORDS: usize = 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderClass {
    Local,
    Cloud,
}

impl ProviderClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Cloud => "cloud",
        }
    }
}

impl From<&ProviderSpec> for ProviderClass {
    fn from(spec: &ProviderSpec) -> Self {
        if spec.is_local() {
            Self::Local
        } else {
            Self::Cloud
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentPolicy {
    Normal,
    Sensitive,
    LocalSystem,
    Unclassified,
}

impl ContentPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Sensitive => "sensitive",
            Self::LocalSystem => "local_system",
            Self::Unclassified => "unclassified",
        }
    }

    fn local_reason_prefix(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Sensitive => "sensitive_content",
            Self::LocalSystem => "local_system_content",
            Self::Unclassified => "unclassified_content",
        }
    }
}

/// Provider availability/latency class derived from the existing runtime
/// snapshot. It never contains secrets or payload data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthClass {
    Healthy,
    Slow,
    Failed,
    Unavailable,
}

impl HealthClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Slow => "slow",
            Self::Failed => "failed",
            Self::Unavailable => "unavailable",
        }
    }

    pub fn from_snapshot(configured: bool, status: &str, circuit_open: bool) -> Self {
        if !configured || circuit_open {
            return Self::Unavailable;
        }
        match status {
            "healthy" => Self::Healthy,
            "slow" => Self::Slow,
            "failed" => Self::Failed,
            // Unknown status strings are fail-closed and never treated as healthy.
            _ => Self::Unavailable,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderInfo {
    pub name: String,
    pub model: String,
    pub class: ProviderClass,
    pub configured: bool,
    pub health: HealthClass,
}

impl ProviderInfo {
    pub fn from_spec(spec: &ProviderSpec, configured: bool, health: HealthClass) -> Self {
        Self {
            name: spec.name().to_string(),
            model: spec.model().trim().to_string(),
            class: ProviderClass::from(spec),
            configured,
            health,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteCandidate {
    pub name: String,
    pub class: ProviderClass,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutePlan {
    pub mode: RoutingMode,
    pub reason: String,
    pub content_policy: ContentPolicy,
    pub complex: bool,
    pub candidates: Vec<RouteCandidate>,
}

impl RoutePlan {
    fn blocked(
        mode: RoutingMode,
        reason: &str,
        content_policy: ContentPolicy,
        complex: bool,
    ) -> Self {
        Self {
            mode,
            reason: reason.to_string(),
            content_policy,
            complex,
            candidates: Vec::new(),
        }
    }

    pub fn candidate_names(&self) -> Vec<&str> {
        self.candidates.iter().map(|item| item.name.as_str()).collect()
    }

    pub fn candidate_class_for(&self, name: &str) -> Option<ProviderClass> {
        self.candidates
            .iter()
            .find(|item| item.name == name)
            .map(|item| item.class)
    }
}

fn candidates(items: Vec<&ProviderInfo>) -> Vec<RouteCandidate> {
    items
        .into_iter()
        .map(|item| RouteCandidate {
            name: item.name.clone(),
            class: item.class,
        })
        .collect()
}

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
}

fn contains_word(text: &str, word: &str) -> bool {
    tokens(text).any(|token| token == word)
}

fn combined_text(messages: &[Message]) -> String {
    let mut text = String::new();
    for message in messages {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&message.content.to_lowercase());
    }
    text
}

pub fn classify_content(messages: &[Message]) -> ContentPolicy {
    // Fail-closed: requests without a clear, known conversation structure are
    // classified as Unclassified and can only run on local providers.
    if messages.is_empty() {
        return ContentPolicy::Unclassified;
    }
    let mut has_user_content = false;
    for message in messages {
        let role = message.role.trim().to_ascii_lowercase();
        if !matches!(role.as_str(), "system" | "user" | "assistant") {
            return ContentPolicy::Unclassified;
        }
        if message.content.trim().is_empty() {
            return ContentPolicy::Unclassified;
        }
        if role == "user" {
            has_user_content = true;
        }
    }
    if !has_user_content {
        return ContentPolicy::Unclassified;
    }
    let text = combined_text(messages);
    if SENSITIVE_MARKERS
        .iter()
        .any(|marker| text.contains(marker))
    {
        return ContentPolicy::Sensitive;
    }
    if LOCAL_SYSTEM_SUBSTRINGS
        .iter()
        .any(|marker| text.contains(marker))
        || LOCAL_SYSTEM_WORDS
            .iter()
            .any(|word| contains_word(&text, word))
    {
        return ContentPolicy::LocalSystem;
    }
    ContentPolicy::Normal
}

/// What the current turn itself asks for, judged without any model call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnAssessment {
    /// Needs analytical depth.
    pub complex: bool,
    /// Only understandable together with earlier messages.
    pub needs_context: bool,
}

/// Judges the latest user message. Earlier messages only say whether there is
/// anything to refer to: a demanding earlier turn does not make this one hard,
/// and length alone never does.
pub fn assess_turn(messages: &[Message]) -> TurnAssessment {
    let Some(position) = messages
        .iter()
        .rposition(|message| message.role.trim().eq_ignore_ascii_case("user"))
    else {
        return TurnAssessment {
            complex: false,
            needs_context: false,
        };
    };
    let current = messages[position].content.to_lowercase();
    let words: Vec<&str> = tokens(&current).collect();
    let any = |list: &[&str]| words.iter().any(|word| list.contains(word));
    let has_history = messages[..position]
        .iter()
        .any(|message| message.role.trim().eq_ignore_ascii_case("assistant"));
    let needs_context = has_history
        && (words.len() <= SHORT_TURN_WORDS
            || (words.len() <= REFERENTIAL_TURN_WORDS && any(REFERENCE_CUES)));
    // A long request counts only when it is also visibly structured.
    let structured = current.chars().count() >= COMPLEXITY_COMPLEX_MIN_CHARS
        && (current.matches('?').count() >= 2
            || current.lines().count() >= 4
            || current.contains("```"));
    TurnAssessment {
        complex: any(STRONG_MARKERS)
            || (any(WEAK_MARKERS) && !any(BRIEF_CUES))
            || KNOWLEDGE_OPENINGS.iter().any(|opening| current.trim_start().starts_with(opening))
            || structured,
        needs_context,
    }
}

pub fn is_complex_task(messages: &[Message]) -> bool {
    assess_turn(messages).complex
}

fn matching_local<'a>(
    local: &[&'a ProviderInfo],
    requested_matches: &[&'a ProviderInfo],
    requested_given: bool,
) -> Vec<&'a ProviderInfo> {
    if requested_given && !requested_matches.is_empty() {
        requested_matches
            .iter()
            .copied()
            .filter(|item| item.class == ProviderClass::Local)
            .collect()
    } else {
        local.to_vec()
    }
}

fn matching_cloud<'a>(
    cloud: &[&'a ProviderInfo],
    requested_matches: &[&'a ProviderInfo],
    requested_given: bool,
) -> Vec<&'a ProviderInfo> {
    if requested_given && !requested_matches.is_empty() {
        requested_matches
            .iter()
            .copied()
            .filter(|item| item.class == ProviderClass::Cloud)
            .collect()
    } else {
        cloud.to_vec()
    }
}

fn local_only_plan<'a>(
    local: Vec<&'a ProviderInfo>,
    mode: RoutingMode,
    reason: &str,
    content_policy: ContentPolicy,
    complex: bool,
) -> RoutePlan {
    RoutePlan {
        mode,
        reason: reason.to_string(),
        content_policy,
        complex,
        candidates: candidates(local),
    }
}

/// Decide the ordered candidate providers for a request. The function is pure
/// and deterministic: no I/O, no time, no randomness, no model call.
pub fn plan_route(
    mode: RoutingMode,
    cloud_opt_in: bool,
    allow_cloud_context: bool,
    requested_model: Option<&str>,
    messages: &[Message],
    providers: &[ProviderInfo],
) -> RoutePlan {
    plan_route_for_turn(
        mode,
        cloud_opt_in,
        allow_cloud_context,
        requested_model,
        messages,
        providers,
        true,
    )
}

/// [`plan_route`] for callers whose local model may not hold the whole
/// conversation: `local_has_context = false` means only the cloud side knows
/// what a follow-up refers to.
pub fn plan_route_for_turn(
    mode: RoutingMode,
    cloud_opt_in: bool,
    allow_cloud_context: bool,
    requested_model: Option<&str>,
    messages: &[Message],
    providers: &[ProviderInfo],
    local_has_context: bool,
) -> RoutePlan {
    let requested = requested_model.map(str::trim).filter(|value| !value.is_empty());
    let requested_given = requested.is_some();
    let requested_matches: Vec<&ProviderInfo> = match requested {
        Some(model) => providers
            .iter()
            .filter(|provider| provider.model == model)
            .collect(),
        None => Vec::new(),
    };
    let requested_has_local = requested_matches
        .iter()
        .any(|provider| provider.class == ProviderClass::Local);
    let requested_has_cloud = requested_matches
        .iter()
        .any(|provider| provider.class == ProviderClass::Cloud);

    let content_policy = classify_content(messages);
    let turn = assess_turn(messages);
    let context_only_in_cloud = turn.needs_context && !local_has_context;
    let complex = turn.complex || context_only_in_cloud;
    let local: Vec<&ProviderInfo> = providers
        .iter()
        .filter(|provider| provider.class == ProviderClass::Local)
        .collect();
    let cloud: Vec<&ProviderInfo> = providers
        .iter()
        .filter(|provider| provider.class == ProviderClass::Cloud)
        .collect();

    // Sensitive content and local system commands never go to the cloud; this
    // overrides the mode and an explicitly requested cloud model.
    if content_policy != ContentPolicy::Normal {
        // In CLOUD mode content that is not cleared for release is refused.
        // Local system requests stay what they are: local functions.
        if mode == RoutingMode::Cloud
            && content_policy != ContentPolicy::LocalSystem
            && !local.is_empty()
        {
            let reason = format!("{}_cloud_mode_blocked", content_policy.local_reason_prefix());
            return RoutePlan::blocked(mode, &reason, content_policy, complex);
        }
        let selected = if requested_given && !requested_matches.is_empty() {
            let local_matches: Vec<&ProviderInfo> = requested_matches
                .iter()
                .copied()
                .filter(|item| item.class == ProviderClass::Local)
                .collect();
            if local_matches.is_empty() {
                local.clone()
            } else {
                local_matches
            }
        } else {
            local.clone()
        };
        let reason = if selected.is_empty() {
            format!("{}_no_local_provider", content_policy.local_reason_prefix())
        } else {
            format!("{}_local_only", content_policy.local_reason_prefix())
        };
        return local_only_plan(selected, mode, &reason, content_policy, complex);
    }

    match mode {
        RoutingMode::Local => {
            let selected = matching_local(&local, &requested_matches, requested_given);
            let reason = if !selected.is_empty() {
                "local_mode"
            } else if requested_given && requested_has_cloud {
                "local_mode_cloud_model_blocked"
            } else {
                "local_mode_no_local_provider"
            };
            local_only_plan(selected, mode, reason, content_policy, complex)
        }
        RoutingMode::Cloud => {
            if !cloud_opt_in {
                return RoutePlan::blocked(
                    mode,
                    "cloud_opt_in_required",
                    content_policy,
                    complex,
                );
            }
            if !allow_cloud_context {
                // Mode opt-in is not data consent: without explicit per-request
                // permission the conversation context must not reach a cloud.
                return RoutePlan::blocked(
                    mode,
                    "cloud_context_sharing_required",
                    content_policy,
                    complex,
                );
            }
            let selected = matching_cloud(&cloud, &requested_matches, requested_given);
            if selected.is_empty() {
                let reason = if requested_given && requested_has_local {
                    "cloud_mode_local_model_blocked"
                } else {
                    "no_cloud_provider_configured"
                };
                return RoutePlan::blocked(mode, reason, content_policy, complex);
            }
            RoutePlan {
                mode,
                reason: "cloud_mode".to_string(),
                content_policy,
                complex,
                candidates: candidates(selected),
            }
        }
        RoutingMode::Hybrid => {
            if !cloud_opt_in {
                let selected = matching_local(&local, &requested_matches, requested_given);
                let reason = if !selected.is_empty() {
                    "hybrid_cloud_opt_in_required_local"
                } else {
                    "cloud_opt_in_required"
                };
                return local_only_plan(selected, mode, reason, content_policy, complex);
            }

            // An explicitly requested cloud model still requires explicit data
            // sharing consent; without it the request stays local (or is
            // blocked when no local provider exists).
            if requested_given && !requested_matches.is_empty() && requested_has_cloud && !allow_cloud_context {
                let local_matches: Vec<&ProviderInfo> = requested_matches
                    .iter()
                    .copied()
                    .filter(|item| item.class == ProviderClass::Local)
                    .collect();
                let selected = if local_matches.is_empty() {
                    local.clone()
                } else {
                    local_matches
                };
                let reason = if selected.is_empty() {
                    "cloud_context_sharing_required"
                } else {
                    "hybrid_context_sharing_required_local"
                };
                return local_only_plan(selected, mode, reason, content_policy, complex);
            }

            // An explicitly requested model is an explicit manual selection.
            if requested_given && !requested_matches.is_empty() {
                if requested_has_local && requested_has_cloud {
                    let all_matches: Vec<&ProviderInfo> = providers
                        .iter()
                        .filter(|provider| requested_matches.iter().any(|m| m.name == provider.name))
                        .collect();
                    return RoutePlan {
                        mode,
                        reason: "hybrid_requested_model_explicit".to_string(),
                        content_policy,
                        complex,
                        candidates: candidates(all_matches),
                    };
                }
                if requested_has_local {
                    let selected: Vec<&ProviderInfo> = requested_matches
                        .iter()
                        .copied()
                        .filter(|item| item.class == ProviderClass::Local)
                        .collect();
                    return RoutePlan {
                        mode,
                        reason: "hybrid_requested_model_local".to_string(),
                        content_policy,
                        complex,
                        candidates: candidates(selected),
                    };
                }
                let selected: Vec<&ProviderInfo> = requested_matches
                    .iter()
                    .copied()
                    .filter(|item| item.class == ProviderClass::Cloud)
                    .collect();
                return RoutePlan {
                    mode,
                    reason: "hybrid_requested_model_cloud_opt_in".to_string(),
                    content_policy,
                    complex,
                    candidates: candidates(selected),
                };
            }

            if !complex {
                let selected = matching_local(&local, &requested_matches, requested_given);
                let reason = if selected.is_empty() {
                    "hybrid_simple_task_no_local_provider"
                } else if turn.needs_context {
                    "hybrid_followup_local"
                } else {
                    "hybrid_simple_task_local"
                };
                return local_only_plan(selected, mode, reason, content_policy, complex);
            }

            if !allow_cloud_context {
                // HYBRID complex tasks without explicit data sharing consent
                // stay local; if no local provider exists the request is
                // blocked instead of leaking context to the cloud.
                let reason = if local.is_empty() {
                    "cloud_context_sharing_required"
                } else {
                    "hybrid_context_sharing_required_local"
                };
                return local_only_plan(local.clone(), mode, reason, content_policy, complex);
            }

            // Only configured cloud providers that are Healthy or Slow are
            // eligible for automatic cloud routing. Failed and unknown health
            // are fail-closed and stay local.
            let usable_cloud: Vec<&ProviderInfo> = cloud
                .iter()
                .copied()
                .filter(|provider| {
                    provider.configured
                        && matches!(provider.health, HealthClass::Healthy | HealthClass::Slow)
                })
                .collect();
            if usable_cloud.is_empty() {
                let selected = local.clone();
                let reason = if selected.is_empty() {
                    "hybrid_cloud_unavailable_no_provider"
                } else {
                    "hybrid_cloud_unavailable_local"
                };
                return local_only_plan(selected, mode, reason, content_policy, complex);
            }

            let cloud_is_slow = usable_cloud
                .iter()
                .all(|provider| provider.health == HealthClass::Slow);
            let local_is_healthy = local
                .iter()
                .any(|provider| provider.configured && provider.health == HealthClass::Healthy);
            if cloud_is_slow && local_is_healthy {
                return local_only_plan(
                    local.clone(),
                    mode,
                    "hybrid_cloud_slow_local",
                    content_policy,
                    complex,
                );
            }

            // Cloud first for an eligible complex task; local providers stay as
            // a fallback after a cloud failure. A local-only route never gets
            // cloud candidates appended, so local failures cannot reach cloud.
            let mut ordered: Vec<RouteCandidate> = candidates(cloud.clone());
            ordered.extend(candidates(local.clone()));
            RoutePlan {
                mode,
                reason: if context_only_in_cloud && !turn.complex {
                    "hybrid_context_only_in_cloud".to_string()
                } else {
                    "hybrid_complex_task_cloud".to_string()
                },
                content_policy,
                complex,
                candidates: ordered,
            }
        }
    }
}

#[cfg(test)]
mod assessment_tests {
    use super::*;

    fn turns(history: bool, question: &str) -> Vec<Message> {
        let message = |role: &str, content: &str| Message {
            role: role.to_string(),
            content: content.to_string(),
        };
        let mut out = Vec::new();
        if history {
            out.push(message("user", "Analysiere die Architektur im Detail"));
            out.push(message("assistant", "Antwort"));
        }
        out.push(message("user", question));
        out
    }

    #[test]
    fn each_turn_is_judged_on_its_own() {
        for (history, question, complex, needs_context) in [
            (true, "Und warum?", false, true),
            (true, "Sag das bitte kürzer", false, true),
            (true, "Erkläre das kurz", false, true),
            (true, "Analysiere das genauer", true, true),
            (true, "Vertiefe den zweiten Punkt", true, true),
            (true, "Nenne mir bitte eine schöne Farbe", false, false),
            (false, "Und warum?", false, false),
            (false, "Erkläre mir die Relativitätstheorie", true, false),
            (false, "Erkläre mir kurz die Photosynthese", false, false),
            (false, "Vergleiche kurz TCP und UDP", true, false),
        ] {
            let got = assess_turn(&turns(history, question));
            assert_eq!(
                (got.complex, got.needs_context),
                (complex, needs_context),
                "{question}"
            );
        }
    }

    #[test]
    fn length_counts_only_together_with_structure() {
        let prose = "Heute war ein schöner Tag und ich erzähle dir davon. ".repeat(30);
        assert!(!assess_turn(&turns(false, &prose)).complex);
        let structured = format!("{prose}\nWas tun?\nWann?\nWie?\n");
        assert!(assess_turn(&turns(false, &structured)).complex);
    }
}
