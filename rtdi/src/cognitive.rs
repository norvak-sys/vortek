//! Local context packet and isolated cognitive-runtime test adapter.
//!
//! The adapter is a deterministic, local-only stand-in for the VORTEK cognitive
//! runtime. It shows what a consumer receives: a byte-bounded packet with
//! selected facts and element references, never the full UI tree and never
//! password elements. No model, network or cloud call exists here.

use serde::{Deserialize, Serialize};

use crate::context::DesktopContext;
use crate::reference::UiRef;

pub const SCHEMA_CONTEXT_PACKET: &str = "vortek.rtdi.context-packet.v1";
pub const SCHEMA_ADAPTER_RESPONSE: &str = "vortek.rtdi.adapter-response.v1";
pub const DEFAULT_PACKET_BYTES: usize = 1800;

/// Bounded, local-only prompt context for one question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextPacket {
    pub schema: String,
    pub context_seq: u64,
    pub context_age_ms: u64,
    pub context_freshness: String,
    pub question: String,
    /// Compact facts (window, monitor, elements) within `bytes_budget`.
    pub facts: Vec<String>,
    /// References for the elements included in `facts`.
    pub element_refs: Vec<UiRef>,
    pub bytes_used: usize,
    pub bytes_budget: usize,
    pub omitted_elements: u32,
    pub privacy: String,
    pub cloud_allowed: bool,
}

/// Deterministic answer of the isolated test adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterResponse {
    pub schema: String,
    pub mode: String,
    pub answered: bool,
    pub answer: String,
    pub context_seq: u64,
    pub context_age_ms: u64,
    pub context_freshness: String,
    pub cloud_used: bool,
    pub packet: ContextPacket,
}

fn question_tokens(question: &str) -> Vec<String> {
    question
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|t| t.len() >= 3)
        .map(str::to_string)
        .collect()
}

/// Build a byte-bounded packet. The question drives selection: elements whose
/// name/role/automation id overlaps the question are ranked first.
pub fn build_context_packet(
    context: &DesktopContext,
    question: &str,
    byte_budget: usize,
) -> ContextPacket {
    let tokens = question_tokens(question);
    let mut facts: Vec<String> = Vec::new();
    let mut refs: Vec<UiRef> = Vec::new();
    let mut used = 0usize;

    let mut push_fact = |fact: String, reference: Option<UiRef>, used: &mut usize| -> bool {
        let cost = fact.len() + 1;
        if *used + cost > byte_budget {
            return false;
        }
        *used += cost;
        facts.push(fact);
        if let Some(r) = reference {
            refs.push(r);
        }
        true
    };

    let header = match &context.foreground {
        Some(fg) => format!(
            "Vordergrundfenster: '{}' | Prozess: {} | PID {} | hwnd {}",
            fg.title,
            fg.process_name.as_deref().unwrap_or("unbekannt"),
            fg.pid,
            fg.hwnd
        ),
        None => "Kein Vordergrundfenster erfasst.".to_string(),
    };
    let _ = push_fact(header, None, &mut used);
    let freshness = format!(
        "Kontext: seq {} | Alter {} ms | Status {}",
        context.seq, context.age_ms, context.freshness
    );
    let _ = push_fact(freshness, None, &mut used);
    if let Some(monitor) = &context.monitor {
        let mon = format!(
            "Monitor: {} | {}x{} | DPI {} | Skalierung {} %",
            monitor.device,
            monitor.bounds.width(),
            monitor.bounds.height(),
            monitor.dpi,
            monitor.scale_percent
        );
        let _ = push_fact(mon, None, &mut used);
    }

    // Rank selected elements by question overlap, then relevance.
    let mut ranked: Vec<(usize, u32)> = context
        .selected
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let mut score = u32::from(c.relevance);
            let name_lc = c.reference.name.to_lowercase();
            let role_lc = c.reference.role.to_lowercase();
            let aid_lc = c
                .reference
                .automation_id
                .as_deref()
                .unwrap_or("")
                .to_lowercase();
            for token in &tokens {
                if name_lc.contains(token) || role_lc.contains(token) || aid_lc.contains(token) {
                    score += 100;
                }
            }
            (i, score)
        })
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1));

    let mut included = 0u32;
    let mut omitted = 0u32;
    for (index, _score) in ranked {
        let chosen = &context.selected[index];
        let bounds = chosen
            .bounds
            .map(|r| format!("{},{} {}x{}", r.left, r.top, r.width(), r.height()))
            .unwrap_or_else(|| "?".into());
        let line = format!(
            "Element [{}] {} '{}'{} | enabled={} | actionable={} | bounds={}",
            chosen.reference.runtime_id.as_ref().map(|ids| ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(".")).unwrap_or_else(|| "ohne-id".into()),
            chosen.reference.role,
            chosen.reference.name,
            chosen
                .reference
                .automation_id
                .as_deref()
                .map(|a| format!(" (id {a})"))
                .unwrap_or_default(),
            chosen.enabled,
            chosen.actionable,
            bounds
        );
        if push_fact(line, Some(chosen.reference.clone()), &mut used) {
            included += 1;
        } else {
            omitted += 1;
        }
    }
    let _ = included;
    ContextPacket {
        schema: SCHEMA_CONTEXT_PACKET.to_string(),
        context_seq: context.seq,
        context_age_ms: context.age_ms,
        context_freshness: context.freshness.clone(),
        question: question.to_string(),
        facts,
        element_refs: refs,
        bytes_used: used,
        bytes_budget: byte_budget,
        omitted_elements: omitted,
        privacy: "local_only".to_string(),
        cloud_allowed: false,
    }
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

/// Isolated, deterministic cognitive-runtime test adapter.
pub struct IsolatedCognitiveAdapter;

impl IsolatedCognitiveAdapter {
    pub fn answer(question: &str, context: &DesktopContext, byte_budget: usize) -> AdapterResponse {
        let packet = build_context_packet(context, question, byte_budget);
        let q = question.to_lowercase();
        let mut answered = true;
        let answer: String = if contains_any(&q, &["welches programm", "welche app", "aktive programm", "aktives programm", "vordergrund", "active app", "foreground"]) {
            match &context.foreground {
                Some(fg) => format!(
                    "Aktiv ist '{}' (Prozess: {}, PID {}).",
                    fg.title,
                    fg.process_name.as_deref().unwrap_or("unbekannt"),
                    fg.pid
                ),
                None => "Es ist kein Vordergrundfenster erfasst.".into(),
            }
        } else if contains_any(&q, &["wo ist", "wo befindet", "finde", "where is"]) {
            let tokens: Vec<String> = question_tokens(question);
            let mut best: Option<(&crate::context::ContextElement, usize)> = None;
            for chosen in &context.selected {
                let hay = format!(
                    "{} {} {}",
                    chosen.reference.role,
                    chosen.reference.name,
                    chosen.reference.automation_id.as_deref().unwrap_or("")
                )
                .to_lowercase();
                let overlap = tokens.iter().filter(|t| hay.contains(t.as_str())).count();
                if overlap > 0 && best.map(|(_, s)| overlap > s).unwrap_or(true) {
                    best = Some((chosen, overlap));
                }
            }
            match best {
                Some((chosen, _)) => format!(
                    "Gefunden: Button/Element {} '{}'{} auf Bildschirmposition {}.",
                    chosen.reference.role,
                    chosen.reference.name,
                    chosen
                        .reference
                        .automation_id
                        .as_deref()
                        .map(|a| format!(" (id {a})"))
                        .unwrap_or_default(),
                    chosen
                        .bounds
                        .map(|r| format!("{},{} ({}x{})", r.left, r.top, r.width(), r.height()))
                        .unwrap_or_else(|| "unbekannt".into())
                ),
                None => {
                    answered = false;
                    "Das gesuchte Element ist nicht im ausgewählten Kontext enthalten.".into()
                }
            }
        } else if contains_any(&q, &["schaltfläche", "schaltflächen", "button", "buttons", "steuerelement", "elemente", "controlls", "controls"]) {
            let active: Vec<String> = context
                .selected
                .iter()
                .filter(|c| c.interactive)
                .map(|c| {
                    format!(
                        "{} '{}'{}",
                        c.reference.role,
                        c.reference.name,
                        if c.enabled { "" } else { " (deaktiviert)" }
                    )
                })
                .collect();
            if active.is_empty() {
                "Im ausgewählten Kontext wurden keine interaktiven Elemente gefunden.".into()
            } else {
                format!("Interaktive Elemente im Vordergrundfenster: {}.", active.join(", "))
            }
        } else if contains_any(&q, &["monitor", "dpi", "skalierung", "auflösung", "resolution"]) {
            match &context.monitor {
                Some(m) => format!(
                    "Aktiver Monitor {}: {}x{} bei DPI {} ({} % Skalierung), primär: {}.",
                    m.device,
                    m.bounds.width(),
                    m.bounds.height(),
                    m.dpi,
                    m.scale_percent,
                    m.primary
                ),
                None => {
                    answered = false;
                    "Keine Monitordaten im Kontext.".into()
                }
            }
        } else if contains_any(&q, &["geändert", "änderung", "veraendert", "change"]) {
            if context.changes.is_empty() {
                "Seit dem vorherigen Kontext wurden keine Änderungen erkannt.".into()
            } else {
                let list: Vec<String> = context
                    .changes
                    .iter()
                    .map(|c| format!("{}: {}", c.kind, c.detail))
                    .collect();
                format!("Erkannte Änderungen: {}.", list.join("; "))
            }
        } else if contains_any(&q, &["klicken", "aktion", "ausführen", "invoke", "eingeben", "setzen"]) {
            let tokens = question_tokens(question);
            let candidate = context.selected.iter().find(|c| {
                let hay = format!("{} {}", c.reference.name, c.reference.role).to_lowercase();
                tokens.iter().any(|t| hay.contains(t.as_str()))
            });
            match candidate {
                Some(c) => format!(
                    "Mögliches Ziel: {} '{}'. Zustandsändernde Aktionen (invoke/set_value) sind nur mit ausdrücklicher Freigabe, Prozess-Allowlist und Bestätigung erlaubt; Passwortfelder und deaktivierte Elemente sind gesperrt.",
                    c.reference.role, c.reference.name
                ),
                None => {
                    answered = false;
                    "Kein passendes Ziel im ausgewählten Kontext. Bitte Element nennen.".into()
                }
            }
        } else {
            answered = false;
            match &context.foreground {
                Some(fg) => format!(
                    "Keine passende Regel für die Frage. Lokaler Kontext: '{}' ({}), {} ausgewählte Elemente.",
                    fg.title,
                    fg.process_name.as_deref().unwrap_or("unbekannt"),
                    context.selected.len()
                ),
                None => "Keine passende Regel und kein Vordergrundfenster erfasst.".into(),
            }
        };
        let answer = if context.freshness != "fresh" {
            match context.freshness.as_str() {
                "stale" => format!(
                    "Hinweis: Der Desktop-Kontext ist veraltet ({} ms alt). {}",
                    context.age_ms, answer
                ),
                _ => format!("Hinweis: Kein aktuelles Vordergrundfenster. {answer}"),
            }
        } else {
            answer
        };
        AdapterResponse {
            schema: SCHEMA_ADAPTER_RESPONSE.to_string(),
            mode: "isolated_test_adapter".to_string(),
            answered,
            answer,
            context_seq: context.seq,
            context_age_ms: context.age_ms,
            context_freshness: context.freshness.clone(),
            cloud_used: false,
            packet,
        }
    }
}
