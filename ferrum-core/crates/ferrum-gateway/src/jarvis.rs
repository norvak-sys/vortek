//! Adapter to the JARVIS brain over its provisional `e01b-stdio/1` transport.
//!
//! JARVIS owns intelligence, context, memory, permissions and provider policy.
//! The gateway only supervises the child process, correlates JSON-Lines
//! requests by id and translates events into the FERRUM integration contract.
//! One trusted parent, no listener on the JARVIS side.
//!
//! CA07-G1-B adds instance identity, dispatch attestation and one bounded,
//! correlated cleanup submission path. No statement in this module is a
//! wait-free or latency guarantee: Drop uses only atomics, `try_lock`-free
//! channels and never performs pipe, network or filesystem I/O.

use std::fs::{File, OpenOptions};
use std::io::Read as _;
use std::path::Path;
use std::{
    collections::{HashMap, VecDeque},
    io::{self, BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError, TrySendError},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{json, Value};

use crate::jarvis_identity::{self, turn_ref as build_turn_ref};
pub use crate::jarvis_identity::{DispatchEvidence, IdentityMode};

/// Maximum accepted text length for an `ask` turn (validated before writing).
pub const MAX_ASK_CHARS: usize = 512;

/// Maximum number of outstanding cleanup reservations and the ring capacity
/// for observable cleanup results.
pub const CLEANUP_CAPACITY: usize = 64;

/// Bridges common German everyday phrasing to the exact intents of the local
/// E01-B JARVIS brain without changing that repository. Only complete,
/// conservative matches are rewritten; everything else is passed through.
/// Never applied to external (FCC) requests.
pub fn normalize_question(text: &str) -> String {
    let trimmed = text.trim();
    let words: Vec<String> = trimmed
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect();
    let has = |needles: &[&str]| words.iter().any(|w| needles.contains(&w.as_str()));
    let first = words.first().map(String::as_str).unwrap_or("");

    // GPU temperature. "wann" covers a common STT confusion of "warm".
    if has(&["grafikkarte", "gpu", "graka"])
        && (has(&["warm", "temperatur", "heiß", "heiss"]) || (first == "wie" && has(&["wann"])))
        && !has(&["heißt"])
    {
        return "Wie warm ist meine Grafikkarte?".to_string();
    }
    // CPU status. Includes typical STT spellings of "CPU" (German letters).
    // JARVIS-native CPU phrases are left untouched.
    if has(&["cpu", "prozessor", "zipperu", "ziperu", "zippu", "zipu", "zehpuh", "sehpuh"])
        && (has(&["sieht", "warm", "wann", "temperatur", "geht", "macht", "ausgelastet", "last"]))
        && !trimmed.to_lowercase().starts_with("wie stark ist meine cpu")
    {
        return "Status".to_string();
    }
    trimmed.to_string()
}

/// Detects two everyday smalltalk intents (greeting and joke request,
/// including common STT variants) and returns a curated German answer.
pub fn smalltalk_answer(text: &str, request_id: &str) -> Option<String> {
    let words: Vec<String> = text
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect();
    let first = words.first().map(String::as_str).unwrap_or("");
    let has = |needles: &[&str]| words.iter().any(|w| needles.contains(&w.as_str()));
    let topic = has(&[
        "cpu", "gpu", "grafikkarte", "temperatur", "status", "ram", "vram", "akku", "festplatte",
    ]);
    let is_greeting = !topic
        && has(&["dir"])
        && has(&["geht"])
        && (has(&["hey", "hallo", "hi", "heyjarvis", "jarvis", "jabys", "heijabys"])
            || words.len() <= 5);
    if is_greeting {
        let _ = request_id;
        return Some(
            "Mir geht es gut, danke der Nachfrage. Ich bin JARVIS, einsatzbereit und hier, um dir zu helfen."
                .to_string(),
        );
    }
    let is_joke = has(&["witz"])
        && (first.starts_with("erzähl") || has(&["mach", "mache", "kenne", "kennst", "gib", "sag"]));
    if is_joke {
        const JOKES: [&str; 2] = [
            "Kleiner Technik-Witz: Warum hat der Computer nie einen Geburtstag gefeiert? Weil er immer nur auf den nächsten Systemfehler gewartet hat.",
            "Kleiner Technik-Witz: Was sagt ein Router, wenn er gelobt wird? Danke, ich leite das weiter.",
        ];
        let index = request_id.bytes().fold(0usize, |acc, b| acc.wrapping_add(b as usize)) % JOKES.len();
        return Some(JOKES[index].to_string());
    }
    None
}

#[derive(Debug, Clone, Default)]
pub struct JarvisConfig {
    pub enabled: bool,
    pub binary: Option<PathBuf>,
    pub personal: bool,
    pub allow_fcc: bool,
    pub identity_mode: IdentityMode,
}

impl JarvisConfig {
    pub fn is_configured(&self) -> bool {
        self.enabled && self.binary.is_some()
    }

    pub fn disabled_reason(&self) -> String {
        if !self.enabled {
            "JARVIS-Adapter ist deaktiviert ([jarvis] enabled oder FERRUM_JARVIS_BIN).".to_string()
        } else {
            "JARVIS-Binary ist nicht konfiguriert ([jarvis] binary oder FERRUM_JARVIS_BIN).".to_string()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeError {
    Unavailable(String),
    Timeout,
    Protocol(String),
    Remote { code: String, message: String },
    NotSent { code: String, message: String },
    Uncertain { code: String, message: String },
    IdSpaceExhausted,
}

impl BridgeError {
    pub fn contract_code(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "jarvis_unavailable",
            Self::Timeout => "jarvis_timeout",
            Self::Protocol(_) => "jarvis_error",
            Self::Remote { code, .. } => crate::contract::map_jarvis_code(code),
            Self::NotSent { code, .. } => crate::contract::map_jarvis_code(code),
            Self::Uncertain { code, .. } => crate::contract::map_jarvis_code(code),
            Self::IdSpaceExhausted => "jarvis_unavailable",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Unavailable(message) => message.clone(),
            Self::Timeout => "JARVIS hat nicht innerhalb des Zeitlimits geantwortet.".to_string(),
            Self::Protocol(message) => format!("Ungültiges JARVIS-Protokollevent: {message}"),
            Self::Remote { message, .. }
            | Self::NotSent { message, .. }
            | Self::Uncertain { message, .. } => message.clone(),
            Self::IdSpaceExhausted => "id_space_exhausted: JARVIS-Turn-ID-Raum erschöpft.".to_string(),
        }
    }

    pub fn dispatch_evidence(&self) -> DispatchEvidence {
        match self {
            Self::Unavailable(_) | Self::NotSent { .. } | Self::IdSpaceExhausted => {
                DispatchEvidence::NotSent
            }
            Self::Timeout | Self::Protocol(_) | Self::Remote { .. } | Self::Uncertain { .. } => {
                DispatchEvidence::Unknown
            }
        }
    }

    pub fn detail(&self) -> Option<&'static str> {
        match self {
            Self::IdSpaceExhausted => Some("id_space_exhausted"),
            _ => None,
        }
    }
}

/// Minimal child abstraction so tests can inject a deterministic mock brain.
pub trait JarvisChild: Send {
    fn write_line(&mut self, line: &str) -> io::Result<()>;
    fn kill(&mut self);
    /// The running binary matches the hash of its build manifest.
    /// Only then may its refusals count as `rejected_by_child`.
    fn provenance_verified(&self) -> bool {
        false
    }
}

pub type Spawner =
    dyn Fn() -> Result<(Box<dyn JarvisChild>, Receiver<String>), String> + Send + Sync;

/// Reply to a non-Ask request together with the child identity stamped by the
/// manager when that reply was produced. Callers must use this value instead
/// of re-reading the current child snapshot later.
#[derive(Debug, Clone)]
pub struct ChildReply {
    pub data: Value,
    pub jarvis_instance_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct JarvisEvent {
    pub event: String,
    pub data: Value,
    pub jarvis_instance_id: Option<String>,
    pub dispatch_evidence: DispatchEvidence,
    /// True only when the terminal `done`/`error` event was produced by the
    /// bound child, never for synthetic manager errors or transport endings.
    pub child_terminal: bool,
    pub cleanup_required: bool,
    pub uncertain: bool,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct BridgeStatus {
    pub configured: bool,
    pub connected: bool,
    pub last_error: Option<String>,
}

// ---------------------------------------------------------------- cleanup state

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupOutcome {
    Written,
    DedupSkipped,
    SkippedInstanceMismatch,
    SkippedChildAbsent,
    WriteFailed,
    SubmitFailed,
    Overflow,
    Lost,
    AckTimeout,
    NotDispatched,
    AlreadyTerminal,
}

impl CleanupOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Written => "written",
            Self::DedupSkipped => "dedup_skipped",
            Self::SkippedInstanceMismatch => "skipped_instance_mismatch",
            Self::SkippedChildAbsent => "skipped_child_absent",
            Self::WriteFailed => "write_failed",
            Self::SubmitFailed => "submit_failed",
            Self::Overflow => "overflow",
            Self::Lost => "lost",
            Self::AckTimeout => "ack_timeout",
            Self::NotDispatched => "not_dispatched",
            Self::AlreadyTerminal => "already_terminal",
        }
    }

    /// True unless a positive, non-uncertain outcome is proven. `NotDispatched`
    /// and `AlreadyTerminal` are only emitted from positive manager evidence
    /// (not-sent request / genuine child terminal); missing records never
    /// produce them.
    pub fn is_unconfirmed(self) -> bool {
        !matches!(
            self,
            Self::Written
                | Self::DedupSkipped
                | Self::NotDispatched
                | Self::AlreadyTerminal
        )
    }

    fn code(self) -> u8 {
        match self {
            Self::Written => 1,
            Self::DedupSkipped => 2,
            Self::SkippedInstanceMismatch => 3,
            Self::SkippedChildAbsent => 4,
            Self::WriteFailed => 5,
            Self::SubmitFailed => 6,
            Self::Overflow => 7,
            Self::Lost => 8,
            Self::AckTimeout => 9,
            Self::NotDispatched => 10,
            Self::AlreadyTerminal => 11,
        }
    }

    fn from_code_value(code: u8) -> Self {
        match code {
            1 => Self::Written,
            2 => Self::DedupSkipped,
            3 => Self::SkippedInstanceMismatch,
            4 => Self::SkippedChildAbsent,
            5 => Self::WriteFailed,
            6 => Self::SubmitFailed,
            7 => Self::Overflow,
            8 => Self::Lost,
            9 => Self::AckTimeout,
            10 => Self::NotDispatched,
            11 => Self::AlreadyTerminal,
            _ => Self::Lost,
        }
    }

    fn from_code(code: u8) -> &'static str {
        match code {
            1 => "written",
            2 => "dedup_skipped",
            3 => "skipped_instance_mismatch",
            4 => "skipped_child_absent",
            5 => "write_failed",
            6 => "submit_failed",
            7 => "overflow",
            8 => "lost",
            9 => "ack_timeout",
            10 => "not_dispatched",
            11 => "already_terminal",
            _ => "unknown",
        }
    }
}

/// Fixed-size, lock-free cleanup bookkeeping.
///
/// Slot encoding: 0 = free; otherwise `(token << 2) | state`, with
/// state 1 = reserved and state 2 = resolved. A slot/ticket pair is released
/// exactly once; whichever side wins the CAS records the single result.
const TOKEN_MASK: u64 = (1u64 << 30) - 1;

fn slot_word(turn: u32, token: u64, state: u64) -> u64 {
    ((turn as u64) << 32) | ((token & TOKEN_MASK) << 2) | state
}

struct CleanupStats {
    slots: [AtomicU64; CLEANUP_CAPACITY],
    slot_outcomes: [AtomicU64; CLEANUP_CAPACITY],
    pending: AtomicU32,
    overflow: AtomicBool,
    unconfirmed: AtomicBool,
    unconfirmed_total: AtomicU64,
    manager_lost: AtomicBool,
    total: AtomicU64,
    recent: [AtomicU64; CLEANUP_CAPACITY],
    recent_idx: AtomicU32,
    next_token: AtomicU64,
    discarded_child_events: AtomicU64,
    id_space_exhausted: AtomicBool,
    active_turns: AtomicU32,
    /// Compacted invalidated turns of the current child. They stay counted in
    /// `active_turns` until that child is gone: forgetting one is not idle.
    evicted_turns: AtomicU32,
}

impl CleanupStats {
    fn new() -> Self {
        Self {
            slots: [const { AtomicU64::new(0) }; CLEANUP_CAPACITY],
            slot_outcomes: [const { AtomicU64::new(0) }; CLEANUP_CAPACITY],
            pending: AtomicU32::new(0),
            overflow: AtomicBool::new(false),
            unconfirmed: AtomicBool::new(false),
            unconfirmed_total: AtomicU64::new(0),
            manager_lost: AtomicBool::new(false),
            total: AtomicU64::new(0),
            recent: [const { AtomicU64::new(0) }; CLEANUP_CAPACITY],
            recent_idx: AtomicU32::new(0),
            next_token: AtomicU64::new(1),
            discarded_child_events: AtomicU64::new(0),
            id_space_exhausted: AtomicBool::new(false),
            active_turns: AtomicU32::new(0),
            evicted_turns: AtomicU32::new(0),
        }
    }

    fn mark_unconfirmed(&self) {
        self.unconfirmed.store(true, Ordering::SeqCst);
        self.unconfirmed_total.fetch_add(1, Ordering::SeqCst);
    }

    fn finish_record(&self, turn: u32, outcome: CleanupOutcome) {
        self.total.fetch_add(1, Ordering::SeqCst);
        if outcome.is_unconfirmed() {
            self.unconfirmed.store(true, Ordering::SeqCst);
            self.unconfirmed_total.fetch_add(1, Ordering::SeqCst);
        }
        let encoded = ((turn as u64) << 8) | outcome.code() as u64;
        let idx = self.recent_idx.fetch_add(1, Ordering::SeqCst) as usize % CLEANUP_CAPACITY;
        self.recent[idx].store(encoded, Ordering::SeqCst);
    }

    fn reserve(&self, turn: u32) -> Option<(usize, u64)> {
        if self
            .pending
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                if current < CLEANUP_CAPACITY as u32 {
                    Some(current + 1)
                } else {
                    None
                }
            })
            .is_err()
        {
            self.overflow.store(true, Ordering::SeqCst);
            self.finish_record(turn, CleanupOutcome::Overflow);
            return None;
        }
        let mut token = 0u64;
        for _ in 0..8 {
            let candidate = self.next_token.fetch_add(1, Ordering::SeqCst) & TOKEN_MASK;
            if candidate != 0 {
                token = candidate;
                break;
            }
        }
        if token == 0 {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            self.overflow.store(true, Ordering::SeqCst);
            self.finish_record(turn, CleanupOutcome::Overflow);
            return None;
        }
        // The turn is published atomically in the slot word together with
        // token and state, so a concurrent resolve_all_lost can never observe
        // state 1 with a stale/turn-0 slot_turns entry.
        let claimed = slot_word(turn, token, 1);
        for index in 0..CLEANUP_CAPACITY {
            if self.slots[index]
                .compare_exchange(0, claimed, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Some((index, token));
            }
        }
        self.pending.fetch_sub(1, Ordering::SeqCst);
        self.overflow.store(true, Ordering::SeqCst);
        self.finish_record(turn, CleanupOutcome::Overflow);
        None
    }

    fn is_pending(&self, slot: usize, token: u64, turn: u32) -> bool {
        slot < CLEANUP_CAPACITY
            && self.slots[slot].load(Ordering::SeqCst) == slot_word(turn, token, 1)
    }

    fn record_direct_outcome(&self, turn: u32, outcome: CleanupOutcome) {
        self.finish_record(turn, outcome);
    }

    fn resolve(&self, slot: usize, token: u64, turn: u32, outcome: CleanupOutcome) -> bool {
        if slot >= CLEANUP_CAPACITY {
            return false;
        }
        let expected = slot_word(turn, token, 1);
        let resolved = slot_word(turn, token, 2);
        if self.slots[slot]
            .compare_exchange(expected, resolved, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        // Publish the outcome before freeing the slot. A losing submitter can
        // then report the winning resolution instead of inventing a result.
        self.slot_outcomes[slot].store(
            ((token & TOKEN_MASK) << 8) | outcome.code() as u64,
            Ordering::SeqCst,
        );
        self.pending.fetch_sub(1, Ordering::SeqCst);
        self.finish_record(turn, outcome);
        self.slots[slot].store(0, Ordering::SeqCst);
        true
    }

    fn outcome_for(&self, slot: usize, token: u64) -> Option<CleanupOutcome> {
        if slot >= CLEANUP_CAPACITY {
            return None;
        }
        let token = token & TOKEN_MASK;
        for _ in 0..10_000 {
            let tag = self.slot_outcomes[slot].load(Ordering::SeqCst);
            if tag >> 8 == token {
                return Some(CleanupOutcome::from_code_value((tag & 0xff) as u8));
            }
            let value = self.slots[slot].load(Ordering::SeqCst);
            if value == 0 {
                return None;
            }
            if (value >> 2) & TOKEN_MASK != token {
                return None;
            }
            std::thread::yield_now();
        }
        None
    }

    fn resolve_all_lost(&self) {
        for index in 0..CLEANUP_CAPACITY {
            loop {
                let value = self.slots[index].load(Ordering::SeqCst);
                if value == 0 || value & 3 != 1 {
                    break;
                }
                let turn = (value >> 32) as u32;
                let token = (value >> 2) & TOKEN_MASK;
                let resolved = slot_word(turn, token, 2);
                if self.slots[index]
                    .compare_exchange(value, resolved, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    continue;
                }
                self.slot_outcomes[index].store(
                    (token << 8) | CleanupOutcome::Lost.code() as u64,
                    Ordering::SeqCst,
                );
                self.pending.fetch_sub(1, Ordering::SeqCst);
                self.finish_record(turn, CleanupOutcome::Lost);
                self.slots[index].store(0, Ordering::SeqCst);
                break;
            }
        }
    }
}

#[cfg(test)]
type TestHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
static SUBMIT_HOOKS: Mutex<Vec<(u64, TestHook)>> = Mutex::new(Vec::new());

#[cfg(test)]
fn take_submit_hook(manager_id: u64) -> Option<TestHook> {
    let mut guard = SUBMIT_HOOKS.lock().ok()?;
    if let Some(position) = guard.iter().position(|(id, _)| *id == manager_id) {
        return Some(guard.remove(position).1);
    }
    None
}

#[derive(Clone)]
struct ManagerIo {
    manager_id: u64,
    cmd_tx: Sender<ManagerCmd>,
    cleanup_tx: SyncSender<CleanupReq>,
    wake_queued: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    bound_children: Arc<Mutex<HashMap<u32, Arc<String>>>>,
    stats: Arc<CleanupStats>,
}

#[derive(Clone)]
struct ManagerArgs {
    spawner: Arc<Spawner>,
    status: Arc<Mutex<BridgeStatus>>,
    gateway_instance_id: Arc<String>,
    order: Arc<Mutex<()>>,
    next_id: Arc<AtomicU64>,
    stats: Arc<CleanupStats>,
    current_jarvis: Arc<Mutex<Option<String>>>,
    wake_queued: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    bound_children: Arc<Mutex<HashMap<u32, Arc<String>>>>,
    #[cfg(test)]
    order_hook: Option<TestHook>,
    #[cfg(test)]
    inbox_hook: Option<TestHook>,
}

enum ManagerCmd {
    Request {
        id: u32,
        line: String,
        subscriber: Sender<Value>,
        no_spawn: bool,
    },
    Wake,
}

#[derive(Clone)]
enum CleanupBinding {
    TurnBound,
    StrictInstance(String),
    LegacyWildcard { spawn_if_absent: bool },
}

#[derive(Clone, Copy)]
pub(crate) enum CleanupOrigin {
    Drop,
    SseDisconnect,
    EmitFailure,
    StreamTimeout,
    TransportDisconnect,
    CollectTimeout,
    Explicit,
    Invalidation,
}

impl CleanupOrigin {
    fn as_str(self) -> &'static str {
        match self {
            Self::Drop => "drop",
            Self::SseDisconnect => "sse_disconnect",
            Self::EmitFailure => "emit_failure",
            Self::StreamTimeout => "stream_timeout",
            Self::TransportDisconnect => "transport_disconnect",
            Self::CollectTimeout => "collect_timeout",
            Self::Explicit => "explicit",
            Self::Invalidation => "invalidation",
        }
    }
}

#[derive(Debug, Clone)]
struct CleanupAck {
    outcome: CleanupOutcome,
    jarvis_instance_id: Option<String>,
}

struct CleanupReq {
    turn: u32,
    target: u32,
    expect_gateway: Option<Arc<String>>,
    binding: CleanupBinding,
    origin: CleanupOrigin,
    slot: usize,
    token: u64,
    ack: Option<Sender<CleanupAck>>,
}

enum SubmitCleanup {
    Submitted(Option<Receiver<CleanupAck>>),
    Immediate(CleanupOutcome),
}

struct BridgeInner {
    config: JarvisConfig,
    spawner: Arc<Spawner>,
    manager: Mutex<Option<ManagerIo>>,
    order: Arc<Mutex<()>>,
    next_id: Arc<AtomicU64>,
    next_ask_seq: AtomicU64,
    asks_started: AtomicU64,
    status: Arc<Mutex<BridgeStatus>>,
    gateway_instance_id: Arc<String>,
    current_jarvis: Arc<Mutex<Option<String>>>,
    cleanup_stats: Arc<CleanupStats>,
    manager_seq: AtomicU64,
}

#[derive(Clone, Debug)]
pub struct CancelReport {
    pub outcome: CleanupOutcome,
    pub gateway_instance_id: String,
    pub jarvis_instance_id: Option<String>,
    pub unconfirmed: bool,
}

#[derive(Clone)]
pub struct JarvisBridge {
    inner: Arc<BridgeInner>,
}

fn allocate_id(
    next_id: &AtomicU64,
    stats: &CleanupStats,
) -> Result<u32, BridgeError> {
    let mut allocated = None;
    let result = next_id.try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
        if current > u32::MAX as u64 {
            None
        } else {
            allocated = Some(current as u32);
            current.checked_add(1)
        }
    });
    match result {
        Ok(_) => allocated.ok_or_else(|| {
            stats.id_space_exhausted.store(true, Ordering::SeqCst);
            BridgeError::IdSpaceExhausted
        }),
        Err(_) => {
            stats.id_space_exhausted.store(true, Ordering::SeqCst);
            Err(BridgeError::IdSpaceExhausted)
        }
    }
}

impl JarvisBridge {
    pub fn from_config(config: &JarvisConfig) -> Self {
        let cfg = config.clone();
        Self::with_spawner(config.clone(), Arc::new(move || spawn_stdio(&cfg)))
    }

    pub fn with_spawner(config: JarvisConfig, spawner: Arc<Spawner>) -> Self {
        let status = BridgeStatus {
            configured: config.is_configured(),
            connected: false,
            last_error: None,
        };
        Self {
            inner: Arc::new(BridgeInner {
                config,
                spawner,
                manager: Mutex::new(None),
                order: Arc::new(Mutex::new(())),
                next_id: Arc::new(AtomicU64::new(1)),
                next_ask_seq: AtomicU64::new(1),
                asks_started: AtomicU64::new(0),
                status: Arc::new(Mutex::new(status)),
                gateway_instance_id: Arc::new(jarvis_identity::new_instance_id()),
                current_jarvis: Arc::new(Mutex::new(None)),
                cleanup_stats: Arc::new(CleanupStats::new()),
                manager_seq: AtomicU64::new(1),
            }),
        }
    }

    pub fn gateway_instance_id(&self) -> &str {
        &self.inner.gateway_instance_id
    }

    pub fn identity_mode(&self) -> IdentityMode {
        self.inner.config.identity_mode
    }

    pub fn current_jarvis_instance_id(&self) -> Option<String> {
        self.inner
            .current_jarvis
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    pub fn asks_started(&self) -> u64 {
        self.inner.asks_started.load(Ordering::SeqCst)
    }

    pub fn status_snapshot(&self) -> BridgeStatus {
        let configured = self.inner.config.is_configured();
        let mut snapshot = self
            .inner
            .status
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        snapshot.configured = configured;
        if !configured {
            snapshot.connected = false;
        }
        snapshot
    }

    pub fn disabled_reason(&self) -> String {
        self.inner.config.disabled_reason()
    }

    pub fn is_configured(&self) -> bool {
        self.inner.config.is_configured()
    }

    pub fn cleanup_status(&self) -> Value {
        let stats = &self.inner.cleanup_stats;
        let count = stats
            .recent_idx
            .load(Ordering::SeqCst)
            .min(CLEANUP_CAPACITY as u32) as usize;
        let mut recent = Vec::with_capacity(count);
        for index in 0..count {
            let encoded = stats.recent[index].load(Ordering::SeqCst);
            if encoded == 0 {
                continue;
            }
            let turn = (encoded >> 8) as u32;
            let reason = CleanupOutcome::from_code((encoded & 0xff) as u8);
            recent.push(json!({"turn": turn, "reason": reason, "origin": "gateway"}));
        }
        json!({
            "unconfirmed": stats.unconfirmed.load(Ordering::SeqCst),
            "overflow": stats.overflow.load(Ordering::SeqCst),
            "managerLost": stats.manager_lost.load(Ordering::SeqCst),
            "total": stats.total.load(Ordering::SeqCst),
            "pending": stats.pending.load(Ordering::SeqCst),
            "unconfirmedTotal": stats.unconfirmed_total.load(Ordering::SeqCst),
            "recent": recent,
            "discardedChildEvents": stats.discarded_child_events.load(Ordering::SeqCst),
            "idSpaceExhausted": stats.id_space_exhausted.load(Ordering::SeqCst),
            "activeTurns": stats.active_turns.load(Ordering::SeqCst)
        })
    }

    fn ensure_manager(&self) -> Result<ManagerIo, BridgeError> {
        let mut guard = self
            .inner
            .manager
            .lock()
            .map_err(|_| BridgeError::Unavailable("JARVIS-Manager-Sperre beschädigt".into()))?;
        if let Some(io) = guard.as_ref() {
            return Ok(io.clone());
        }
        let (tx, rx) = mpsc::channel::<ManagerCmd>();
        let (cleanup_tx, cleanup_rx) = mpsc::sync_channel::<CleanupReq>(CLEANUP_CAPACITY);
        let wake_queued = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let bound_children = Arc::new(Mutex::new(HashMap::<u32, Arc<String>>::new()));
        let manager_id = self.inner.manager_seq.fetch_add(1, Ordering::SeqCst);
        let io = ManagerIo {
            manager_id,
            cmd_tx: tx,
            cleanup_tx,
            wake_queued: wake_queued.clone(),
            closed: closed.clone(),
            bound_children: bound_children.clone(),
            stats: self.inner.cleanup_stats.clone(),
        };
        let args = ManagerArgs {
            spawner: self.inner.spawner.clone(),
            status: self.inner.status.clone(),
            gateway_instance_id: self.inner.gateway_instance_id.clone(),
            order: self.inner.order.clone(),
            next_id: self.inner.next_id.clone(),
            stats: self.inner.cleanup_stats.clone(),
            current_jarvis: self.inner.current_jarvis.clone(),
            wake_queued,
            closed,
            bound_children,
            #[cfg(test)]
            order_hook: None,
            #[cfg(test)]
            inbox_hook: None,
        };
        thread::Builder::new()
            .name("jarvis-bridge".to_string())
            .spawn(move || manager_loop(args, rx, cleanup_rx))
            .map_err(|error| {
                BridgeError::Unavailable(format!("JARVIS-Manager konnte nicht starten: {error}"))
            })?;
        *guard = Some(io.clone());
        Ok(io)
    }

    fn clear_manager_if(&self, io: &ManagerIo) {
        if let Ok(mut guard) = self.inner.manager.lock() {
            if guard.as_ref().map(|current| current.manager_id) == Some(io.manager_id) {
                *guard = None;
            }
        }
    }

    fn current_manager(&self) -> Option<ManagerIo> {
        self.inner
            .manager
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn dispatch(
        &self,
        id: u32,
        line: String,
        subscriber: Sender<Value>,
        no_spawn: bool,
    ) -> Result<ManagerIo, BridgeError> {
        let send_attempt = |io: &ManagerIo| -> Result<(), ()> {
            io.cmd_tx
                .send(ManagerCmd::Request {
                    id,
                    line: line.clone(),
                    subscriber: subscriber.clone(),
                    no_spawn,
                })
                .map_err(|_| ())
        };
        if let Ok(io) = self.ensure_manager() {
            if send_attempt(&io).is_ok() {
                return Ok(io);
            }
            self.clear_manager_if(&io);
        }
        let io = self.ensure_manager()?;
        if send_attempt(&io).is_ok() {
            return Ok(io);
        }
        self.clear_manager_if(&io);
        Err(BridgeError::Unavailable(
            "JARVIS-Manager nicht erreichbar".into(),
        ))
    }

    fn allocate_ask_seq(&self) -> Result<u64, BridgeError> {
        let mut allocated = None;
        let result = self
            .inner
            .next_ask_seq
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                if current == u64::MAX {
                    None
                } else {
                    allocated = Some(current);
                    current.checked_add(1)
                }
            });
        match (result, allocated) {
            (Ok(_), Some(seq)) => {
                self.inner.asks_started.fetch_max(seq, Ordering::SeqCst);
                Ok(seq)
            }
            _ => {
                self.inner
                    .cleanup_stats
                    .id_space_exhausted
                    .store(true, Ordering::SeqCst);
                Err(BridgeError::IdSpaceExhausted)
            }
        }
    }

    fn request_internal(
        &self,
        payload: Value,
        timeout: Duration,
        no_spawn: bool,
    ) -> Result<ChildReply, BridgeError> {
        if !self.inner.config.is_configured() {
            return Err(BridgeError::Unavailable(self.inner.config.disabled_reason()));
        }
        let Value::Object(mut object) = payload else {
            return Err(BridgeError::Protocol(
                "request payload must be an object".to_string(),
            ));
        };
        if !object.contains_key("op") {
            return Err(BridgeError::Protocol("request payload needs op".to_string()));
        }
        let order = self
            .inner
            .order
            .lock()
            .map_err(|_| BridgeError::NotSent {
                code: "bridge_unavailable".to_string(),
                message: "ID lock".to_string(),
            })?;
        let id = allocate_id(&self.inner.next_id, &self.inner.cleanup_stats)?;
        object.insert("id".to_string(), json!(id));
        let line = Value::Object(object).to_string();
        let (tx, rx) = mpsc::channel::<Value>();
        self.dispatch(id, line, tx, no_spawn)?;
        drop(order);

        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(BridgeError::Timeout);
            }
            let value = match rx.recv_timeout(remaining) {
                Ok(value) => value,
                Err(RecvTimeoutError::Timeout) => return Err(BridgeError::Timeout),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(BridgeError::Uncertain {
                        code: "bridge_unavailable".to_string(),
                        message: "JARVIS-Verbindung wurde beendet.".to_string(),
                    });
                }
            };
            let event = value.get("event").and_then(Value::as_str).unwrap_or("");
            let data = value.get("data").cloned().unwrap_or(Value::Null);
            let reply_jid = value
                .get("_ferrum")
                .and_then(|meta| meta.get("jarvisInstanceId"))
                .and_then(Value::as_str)
                .map(str::to_string);
            match event {
                "done" => {
                    return Ok(ChildReply {
                        data,
                        jarvis_instance_id: reply_jid,
                    })
                }
                "error" => {
                    let code = data
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("worker_error")
                        .to_string();
                    let message = data
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("JARVIS-Anfrage fehlgeschlagen.")
                        .to_string();
                    return Err(BridgeError::Remote { code, message });
                }
                _ => continue,
            }
        }
    }

    /// Sends one request and waits for its `done` (or maps `error`).
    pub fn request(&self, payload: Value, timeout: Duration) -> Result<Value, BridgeError> {
        self.request_internal(payload, timeout, false)
            .map(|reply| reply.data)
    }

    /// Like `request`, but preserves the identity stamped on the child reply.
    pub fn request_with_identity(
        &self,
        payload: Value,
        timeout: Duration,
    ) -> Result<ChildReply, BridgeError> {
        self.request_internal(payload, timeout, false)
    }

    /// Status probe variant that never triggers a lazy child spawn.
    pub fn request_no_spawn(
        &self,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, BridgeError> {
        self.request_internal(payload, timeout, true)
            .map(|reply| reply.data)
    }

    pub fn request_no_spawn_with_identity(
        &self,
        payload: Value,
        timeout: Duration,
    ) -> Result<ChildReply, BridgeError> {
        self.request_internal(payload, timeout, true)
    }

    pub async fn request_with_identity_async(
        &self,
        payload: Value,
        timeout: Duration,
    ) -> Result<ChildReply, BridgeError> {
        let bridge = self.clone();
        tokio::task::spawn_blocking(move || bridge.request_with_identity(payload, timeout))
            .await
            .map_err(|error| {
                BridgeError::Unavailable(format!("JARVIS-Task fehlgeschlagen: {error}"))
            })?
    }

    pub async fn request_no_spawn_with_identity_async(
        &self,
        payload: Value,
        timeout: Duration,
    ) -> Result<ChildReply, BridgeError> {
        let bridge = self.clone();
        tokio::task::spawn_blocking(move || {
            bridge.request_no_spawn_with_identity(payload, timeout)
        })
        .await
        .map_err(|error| {
            BridgeError::Unavailable(format!("JARVIS-Task fehlgeschlagen: {error}"))
        })?
    }

    pub async fn request_async(
        &self,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, BridgeError> {
        self.request_with_identity_async(payload, timeout)
            .await
            .map(|reply| reply.data)
    }

    pub async fn request_no_spawn_async(
        &self,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, BridgeError> {
        self.request_no_spawn_with_identity_async(payload, timeout)
            .await
            .map(|reply| reply.data)
    }

    /// Sends an `ask` turn and returns a streaming receiver of raw JARVIS events.
    pub fn ask(&self, text: &str, external: bool) -> Result<AskStream, BridgeError> {
        self.ask_channel(text, external, false)
    }

    pub fn ask_channel(&self, text: &str, external: bool, voice: bool) -> Result<AskStream, BridgeError> {
        self.ask_with_turn(text, external, voice, None)
    }

    /// Allocates a turn id and ask sequence for a turn the gateway answers
    /// itself (cloud route). Same counters as child turns, so ids never clash.
    pub fn reserve_turn(&self) -> Result<(u32, u64), BridgeError> {
        let _order = self.inner.order.lock().map_err(|_| BridgeError::NotSent {
            code: "bridge_unavailable".to_string(),
            message: "ID lock".to_string(),
        })?;
        let id = allocate_id(&self.inner.next_id, &self.inner.cleanup_stats)?;
        Ok((id, self.allocate_ask_seq()?))
    }

    /// Like `ask_channel`; `reserved` keeps an already announced turn identity.
    pub fn ask_with_turn(
        &self,
        text: &str,
        external: bool,
        voice: bool,
        reserved: Option<(u32, u64)>,
    ) -> Result<AskStream, BridgeError> {
        if !self.inner.config.is_configured() {
            return Err(BridgeError::Unavailable(self.inner.config.disabled_reason()));
        }
        if external {
            return Err(BridgeError::NotSent {
                code: "mode_blocked".to_string(),
                message: "Der alte Online-Pfad ist in diesem Build nicht vorhanden.".to_string(),
            });
        }
        if text.trim().is_empty() {
            return Err(BridgeError::NotSent {
                code: "bad_input".to_string(),
                message: "Der Text darf nicht leer sein.".to_string(),
            });
        }
        if text.len() > MAX_ASK_CHARS {
            return Err(BridgeError::NotSent {
                code: "bad_input".to_string(),
                message: format!("Der Text ist zu lang (maximal {MAX_ASK_CHARS} UTF-8-Bytes)."),
            });
        }
        let order = self
            .inner
            .order
            .lock()
            .map_err(|_| BridgeError::NotSent {
                code: "bridge_unavailable".to_string(),
                message: "ID lock".to_string(),
            })?;
        let (id, ask_seq) = match reserved {
            Some(turn) => turn,
            None => (
                allocate_id(&self.inner.next_id, &self.inner.cleanup_stats)?,
                self.allocate_ask_seq()?,
            ),
        };
        let payload = if voice {
            json!({"op":"ask","id":id,"text":text,"voice":true})
        } else {
            json!({"op":"ask","id":id,"text":text})
        };
        let line = payload.to_string();
        if line.len() > 4000 {
            return Err(BridgeError::NotSent {
                code: "bad_input".to_string(),
                message: "Die Anfrage überschreitet die Zeilengrenze von e01b-stdio/1.".to_string(),
            });
        }
        let (tx, rx) = mpsc::channel::<Value>();
        let manager = self.dispatch(id, line, tx, false)?;
        drop(order);
        Ok(AskStream {
            id,
            gateway_instance_id: self.inner.gateway_instance_id.clone(),
            ask_seq,
            manager,
            rx,
            deadline: Instant::now() + Duration::from_secs(120),
            finished: false,
            child_terminal: false,
            cleanup_required: true,
            jarvis_instance_id: None,
            cleanup_state: AtomicU8::new(0),
        })
    }

    /// Legacy one-shot explicit cancel (kept for compatibility); it uses the
    /// same cleanup submission mechanism as every other cancellation path.
    pub fn cancel(&self, target: u32) -> Result<Value, BridgeError> {
        let report = self.cancel_controlled(
            target,
            None,
            None,
            false,
            Duration::from_millis(250),
        )?;
        Ok(json!({
            "cleanup": report.outcome.as_str(),
            "gatewayInstanceId": report.gateway_instance_id,
            "jarvisInstanceId": report.jarvis_instance_id,
            "unconfirmed": report.unconfirmed
        }))
    }

    /// Explicit cancellation through the single correlated cleanup path.
    pub fn cancel_controlled(
        &self,
        target: u32,
        gateway_instance_id: Option<&str>,
        jarvis_instance_id: Option<&str>,
        strict: bool,
        ack_timeout: Duration,
    ) -> Result<CancelReport, BridgeError> {
        if !self.inner.config.is_configured() {
            return Err(BridgeError::Unavailable(self.inner.config.disabled_reason()));
        }
        let correlated = strict || jarvis_instance_id.is_some();
        let initial_jid = jarvis_instance_id
            .map(str::to_string)
            .or_else(|| self.current_jarvis_instance_id());
        let io = if correlated {
            match self.current_manager() {
                Some(io) => io,
                None => {
                    let outcome = CleanupOutcome::SkippedChildAbsent;
                    self.inner
                        .cleanup_stats
                        .record_direct_outcome(target, outcome);
                    return Ok(CancelReport {
                        outcome,
                        gateway_instance_id: self.gateway_instance_id().to_string(),
                        jarvis_instance_id: None,
                        unconfirmed: outcome.is_unconfirmed(),
                    });
                }
            }
        } else {
            self.ensure_manager()?
        };
        let binding = if let Some(jid) = jarvis_instance_id {
            CleanupBinding::StrictInstance(jid.to_string())
        } else if strict {
            CleanupBinding::StrictInstance(String::new())
        } else {
            CleanupBinding::LegacyWildcard {
                spawn_if_absent: true,
            }
        };
        let expect_gateway = if correlated {
            gateway_instance_id.map(|value| Arc::new(value.to_string()))
        } else {
            None
        };
        match submit_cleanup(
            &io,
            target,
            target,
            expect_gateway,
            binding,
            CleanupOrigin::Explicit,
            true,
        ) {
            SubmitCleanup::Immediate(outcome) => Ok(CancelReport {
                outcome,
                gateway_instance_id: self.gateway_instance_id().to_string(),
                jarvis_instance_id: initial_jid,
                unconfirmed: outcome.is_unconfirmed(),
            }),
            SubmitCleanup::Submitted(Some(rx)) => match rx.recv_timeout(ack_timeout) {
                Ok(ack) => Ok(CancelReport {
                    outcome: ack.outcome,
                    gateway_instance_id: self.gateway_instance_id().to_string(),
                    jarvis_instance_id: ack.jarvis_instance_id.or(initial_jid),
                    unconfirmed: ack.outcome.is_unconfirmed(),
                }),
                Err(RecvTimeoutError::Timeout) => {
                    self.inner.cleanup_stats.mark_unconfirmed();
                    Ok(CancelReport {
                        outcome: CleanupOutcome::AckTimeout,
                        gateway_instance_id: self.gateway_instance_id().to_string(),
                        jarvis_instance_id: initial_jid,
                        unconfirmed: true,
                    })
                }
                Err(RecvTimeoutError::Disconnected) => Ok(CancelReport {
                    outcome: CleanupOutcome::Lost,
                    gateway_instance_id: self.gateway_instance_id().to_string(),
                    jarvis_instance_id: initial_jid,
                    unconfirmed: true,
                }),
            },
            SubmitCleanup::Submitted(None) => Ok(CancelReport {
                outcome: CleanupOutcome::Written,
                gateway_instance_id: self.gateway_instance_id().to_string(),
                jarvis_instance_id: initial_jid,
                unconfirmed: false,
            }),
        }
    }
}

fn resolve_or_actual(
    io: &ManagerIo,
    slot: usize,
    token: u64,
    turn: u32,
    outcome: CleanupOutcome,
) -> CleanupOutcome {
    if io.stats.resolve(slot, token, turn, outcome) {
        outcome
    } else {
        io.stats
            .outcome_for(slot, token)
            .unwrap_or(CleanupOutcome::Lost)
    }
}

fn submit_cleanup(
    io: &ManagerIo,
    turn: u32,
    target: u32,
    expect_gateway: Option<Arc<String>>,
    binding: CleanupBinding,
    origin: CleanupOrigin,
    want_ack: bool,
) -> SubmitCleanup {
    let (slot, token) = match io.stats.reserve(turn) {
        Some(reserved) => reserved,
        None => return SubmitCleanup::Immediate(CleanupOutcome::Overflow),
    };
    #[cfg(test)]
    if let Some(hook) = take_submit_hook(io.manager_id) {
        hook();
    }
    // Shutdown fence: once the manager has closed its submission lifecycle no
    // new request enters the inbox. The reservation resolves locally or adopts
    // the winning manager outcome so caller and registry always agree.
    if io.closed.load(Ordering::SeqCst) {
        let outcome = resolve_or_actual(io, slot, token, turn, CleanupOutcome::SubmitFailed);
        return SubmitCleanup::Immediate(outcome);
    }
    let (ack_tx, ack_rx) = if want_ack {
        let (tx, rx) = mpsc::channel::<CleanupAck>();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let req = CleanupReq {
        turn,
        target,
        expect_gateway,
        binding,
        origin,
        slot,
        token,
        ack: ack_tx,
    };
    match io.cleanup_tx.try_send(req) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            let outcome = resolve_or_actual(io, slot, token, turn, CleanupOutcome::Overflow);
            return SubmitCleanup::Immediate(outcome);
        }
        Err(TrySendError::Disconnected(_)) => {
            let outcome = resolve_or_actual(io, slot, token, turn, CleanupOutcome::SubmitFailed);
            return SubmitCleanup::Immediate(outcome);
        }
    }
    if io.closed.load(Ordering::SeqCst) {
        let outcome = resolve_or_actual(io, slot, token, turn, CleanupOutcome::SubmitFailed);
        return SubmitCleanup::Immediate(outcome);
    }
    if io
        .wake_queued
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        if io.cmd_tx.send(ManagerCmd::Wake).is_err() {
            io.wake_queued.store(false, Ordering::SeqCst);
            let outcome = resolve_or_actual(io, slot, token, turn, CleanupOutcome::SubmitFailed);
            return SubmitCleanup::Immediate(outcome);
        }
    }
    SubmitCleanup::Submitted(ack_rx)
}

pub struct AskStream {
    pub id: u32,
    gateway_instance_id: Arc<String>,
    ask_seq: u64,
    manager: ManagerIo,
    rx: Receiver<Value>,
    deadline: Instant,
    finished: bool,
    child_terminal: bool,
    cleanup_required: bool,
    jarvis_instance_id: Option<String>,
    cleanup_state: AtomicU8,
}

/// Non-blocking style poll result for cancellable SSE streaming.
pub enum EventPoll {
    Event(JarvisEvent),
    Idle,
    Closed,
}

impl AskStream {
    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn ask_seq(&self) -> u64 {
        self.ask_seq
    }

    pub fn gateway_instance_id(&self) -> &str {
        self.gateway_instance_id.as_str()
    }

    /// Child the manager bound this ask to, once it has written the request.
    pub fn bound_jarvis_instance_id(&mut self) -> Option<&str> {
        self.sync_bound_jid();
        self.jarvis_instance_id.as_deref()
    }

    pub fn observed_jarvis_instance_id(&self) -> Option<&str> {
        self.jarvis_instance_id.as_deref()
    }

    pub fn turn_ref_for(&self, jarvis_instance_id: Option<&str>) -> Value {
        build_turn_ref(
            self.gateway_instance_id.as_str(),
            jarvis_instance_id.or(self.jarvis_instance_id.as_deref()),
            self.id,
            self.ask_seq,
        )
    }

    fn sync_bound_jid(&mut self) {
        if self.jarvis_instance_id.is_none() {
            if let Ok(guard) = self.manager.bound_children.lock() {
                if let Some(jid) = guard.get(&self.id) {
                    self.jarvis_instance_id = Some(jid.as_ref().clone());
                }
            }
        }
    }

    fn decode_event(&mut self, value: Value) -> JarvisEvent {
        self.sync_bound_jid();
        let event = value
            .get("event")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let data = value.get("data").cloned().unwrap_or(Value::Null);
        let meta = value.get("_ferrum");
        if let Some(jarvis) = meta
            .and_then(|m| m.get("jarvisInstanceId"))
            .and_then(Value::as_str)
        {
            self.jarvis_instance_id = Some(jarvis.to_string());
        }
        let dispatch_evidence = match meta
            .and_then(|m| m.get("dispatchEvidence"))
            .and_then(Value::as_str)
        {
            Some("not_sent") => DispatchEvidence::NotSent,
            Some("rejected_by_child") => DispatchEvidence::RejectedByChild,
            _ => DispatchEvidence::Unknown,
        };
        let terminal = matches!(event.as_str(), "done" | "error");
        let child_terminal = terminal
            && meta
                .and_then(|m| m.get("terminalFromChild"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let cleanup_required = meta
            .and_then(|m| m.get("cleanupRequired"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let uncertain = meta
            .and_then(|m| m.get("uncertain"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if terminal {
            self.finished = true;
            if child_terminal {
                self.child_terminal = true;
            }
            self.cleanup_required = cleanup_required && !child_terminal;
        }
        let event = if matches!(event.as_str(), "start" | "delta" | "done" | "error") {
            event
        } else {
            "unknown".to_string()
        };
        JarvisEvent {
            event,
            data,
            jarvis_instance_id: self.jarvis_instance_id.clone(),
            dispatch_evidence,
            child_terminal,
            cleanup_required,
            uncertain,
        }
    }

    /// Polls for the next event without treating a short idle wait as terminal.
    pub fn poll_event(&mut self, timeout: Duration) -> Result<EventPoll, BridgeError> {
        if self.finished {
            return Ok(EventPoll::Closed);
        }
        let remaining_total = self.deadline.saturating_duration_since(Instant::now());
        if remaining_total.is_zero() {
            self.finished = true;
            return Err(BridgeError::Timeout);
        }
        let wait = remaining_total.min(timeout);
        let value = match self.rx.recv_timeout(wait) {
            Ok(value) => value,
            Err(RecvTimeoutError::Timeout) => return Ok(EventPoll::Idle),
            Err(RecvTimeoutError::Disconnected) => {
                self.finished = true;
                self.sync_bound_jid();
                return Err(BridgeError::Uncertain {
                    code: "bridge_unavailable".to_string(),
                    message: "JARVIS-Verbindung wurde beendet.".to_string(),
                });
            }
        };
        Ok(EventPoll::Event(self.decode_event(value)))
    }

    /// Returns the next protocol event. `Ok(None)` means the stream has ended.
    pub fn next_event(&mut self, timeout: Duration) -> Result<Option<JarvisEvent>, BridgeError> {
        if self.finished {
            return Ok(None);
        }
        let remaining_total = self.deadline.saturating_duration_since(Instant::now());
        if remaining_total.is_zero() {
            self.finished = true;
            return Err(BridgeError::Timeout);
        }
        let wait = remaining_total.min(timeout);
        let value = match self.rx.recv_timeout(wait) {
            Ok(value) => value,
            Err(RecvTimeoutError::Timeout) => {
                self.finished = true;
                self.sync_bound_jid();
                return Err(BridgeError::Timeout);
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.finished = true;
                self.sync_bound_jid();
                return Err(BridgeError::Uncertain {
                    code: "bridge_unavailable".to_string(),
                    message: "JARVIS-Verbindung wurde beendet.".to_string(),
                });
            }
        };
        Ok(Some(self.decode_event(value)))
    }

    /// Submits cleanup through the single bounded path. Returns `false` when a
    /// cleanup was already requested or the child already produced a terminal
    /// event (`done`/`error` from the child).
    pub(crate) fn request_cleanup(&self, origin: CleanupOrigin) -> bool {
        if self.child_terminal || !self.cleanup_required {
            return false;
        }
        if self
            .cleanup_state
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        let result = submit_cleanup(
            &self.manager,
            self.id,
            self.id,
            Some(self.gateway_instance_id.clone()),
            CleanupBinding::TurnBound,
            origin,
            false,
        );
        matches!(result, SubmitCleanup::Submitted(_))
    }

    pub fn cancel(&self) -> Result<Value, BridgeError> {
        let submitted = self.request_cleanup(CleanupOrigin::Explicit);
        Ok(json!({"cleanup": if submitted { "submitted" } else { "deduplicated" }}))
    }
}

impl Drop for AskStream {
    fn drop(&mut self) {
        let _ = self.request_cleanup(CleanupOrigin::Drop);
    }
}

// ---------------------------------------------------------------- manager loop

const RETIRED_CAPACITY: usize = 256;
/// Upper bound of invalidated turns kept while their child never sends a
/// terminal. Older ones are compacted into a counter (see `compact_invalidated`).
const INVALIDATED_CAPACITY: usize = 256;
/// Child lines handled per manager pass before the command queue is served
/// again. One line per pass let sustained command traffic starve the child.
const CHILD_LINES_PER_PASS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RetiredKind {
    NotSent,
    Terminal,
}

#[derive(Clone)]
struct RetiredTurn {
    turn: u32,
    jarvis_instance_id: Option<String>,
    kind: RetiredKind,
}

struct TurnRecord {
    jarvis_instance_id: String,
    saw_start: bool,
    saw_delta: bool,
    cancel_submitted: bool,
    invalidated: bool,
    invalidation_cleanup: bool,
}

struct ManagerState {
    args: ManagerArgs,
    cmd_rx: Receiver<ManagerCmd>,
    cleanup_rx: Receiver<CleanupReq>,
    child: Option<Box<dyn JarvisChild>>,
    lines: Option<Receiver<String>>,
    subscribers: HashMap<u32, Sender<Value>>,
    turns: HashMap<u32, TurnRecord>,
    retired: VecDeque<RetiredTurn>,
    pending_invalidations: Vec<u32>,
    last_spawn_fail: Option<Instant>,
    last_spawn_error: Option<String>,
    shutdown: bool,
}

impl ManagerState {
    fn current_jid(&self) -> Option<String> {
        self.args
            .current_jarvis
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn set_current_jid(&self, jid: Option<String>) {
        if let Ok(mut guard) = self.args.current_jarvis.lock() {
            *guard = jid;
        }
    }

    fn forget_bound_turn(&self, id: u32) {
        if let Ok(mut guard) = self.args.bound_children.lock() {
            guard.remove(&id);
        }
    }

    fn remember_retired(&mut self, turn: u32, jarvis_instance_id: Option<String>, kind: RetiredKind) {
        while self.retired.len() >= RETIRED_CAPACITY {
            self.retired.pop_front();
        }
        self.retired.push_back(RetiredTurn {
            turn,
            jarvis_instance_id,
            kind,
        });
    }

    fn retired_lookup(&self, turn: u32) -> Option<RetiredTurn> {
        self.retired
            .iter()
            .rev()
            .find(|entry| entry.turn == turn)
            .cloned()
    }

    fn spawn_child(&mut self) -> Result<String, String> {
        match (self.args.spawner)() {
            Ok((new_child, new_lines)) => {
                let jid = jarvis_identity::new_instance_id();
                self.child = Some(new_child);
                self.lines = Some(new_lines);
                self.last_spawn_fail = None;
                self.last_spawn_error = None;
                self.set_current_jid(Some(jid.clone()));
                if let Ok(mut guard) = self.args.status.lock() {
                    guard.connected = true;
                    guard.last_error = None;
                }
                Ok(jid)
            }
            Err(message) => {
                self.last_spawn_fail = Some(Instant::now());
                self.last_spawn_error = Some(message.clone());
                if let Ok(mut guard) = self.args.status.lock() {
                    guard.connected = false;
                    guard.last_error = Some(message.clone());
                }
                Err(message)
            }
        }
    }

    fn stamp(
        &self,
        id: u32,
        event: &str,
        data: Value,
        jid: Option<&str>,
        evidence: DispatchEvidence,
        terminal_from_child: bool,
        cleanup_required: bool,
        uncertain: bool,
    ) -> Value {
        json!({
            "id": id,
            "event": event,
            "data": data,
            "_ferrum": {
                "gatewayInstanceId": self.args.gateway_instance_id.as_str(),
                "jarvisInstanceId": jid,
                "dispatchEvidence": evidence.as_str(),
                "terminalFromChild": terminal_from_child,
                "cleanupRequired": cleanup_required,
                "uncertain": uncertain
            }
        })
    }

    fn send_error_to_subscriber(
        &mut self,
        id: u32,
        subscriber: &Sender<Value>,
        jid: Option<&str>,
        evidence: DispatchEvidence,
        cleanup_required: bool,
        uncertain: bool,
        code: &str,
        message: &str,
    ) {
        let data = json!({"code": code, "message": message});
        let value = self.stamp(
            id,
            "error",
            data,
            jid,
            evidence,
            false,
            cleanup_required,
            uncertain,
        );
        let _ = subscriber.send(value);
    }

    fn record_not_sent(&mut self, id: u32) {
        self.remember_retired(id, None, RetiredKind::NotSent);
    }

    fn handle_request(
        &mut self,
        id: u32,
        line: String,
        subscriber: Sender<Value>,
        no_spawn: bool,
    ) {
        if self.child.is_none() {
            if no_spawn {
                self.record_not_sent(id);
                let data = json!({"code": "bridge_unavailable", "message": "JARVIS-Kind nicht verbunden (no_spawn).", "notWritten": true});
                let value = self.stamp(
                    id,
                    "error",
                    data,
                    None,
                    DispatchEvidence::NotSent,
                    false,
                    false,
                    false,
                );
                let _ = subscriber.send(value);
                return;
            }
            let recently_failed = self
                .last_spawn_fail
                .map(|at| at.elapsed() < Duration::from_secs(2))
                .unwrap_or(false);
            if recently_failed {
                self.record_not_sent(id);
                let message = self
                    .last_spawn_error
                    .clone()
                    .unwrap_or_else(|| "JARVIS nicht verfügbar.".to_string());
                let data = json!({"code": "bridge_unavailable", "message": message, "notWritten": true});
                let value = self.stamp(
                    id,
                    "error",
                    data,
                    None,
                    DispatchEvidence::NotSent,
                    false,
                    false,
                    false,
                );
                let _ = subscriber.send(value);
                continue_spawn_backoff();
                return;
            }
            if let Err(message) = self.spawn_child() {
                self.record_not_sent(id);
                let data = json!({"code": "bridge_unavailable", "message": message, "notWritten": true});
                let value = self.stamp(
                    id,
                    "error",
                    data,
                    None,
                    DispatchEvidence::NotSent,
                    false,
                    false,
                    false,
                );
                let _ = subscriber.send(value);
                return;
            }
        }
        let jid = self.current_jid().unwrap_or_default();
        self.subscribers.insert(id, subscriber);
        if self
            .turns
            .insert(
                id,
                TurnRecord {
                    jarvis_instance_id: jid.clone(),
                    saw_start: false,
                    saw_delta: false,
                    cancel_submitted: false,
                    invalidated: false,
                    invalidation_cleanup: false,
                },
            )
            .is_none()
        {
            self.args.stats.active_turns.fetch_add(1, Ordering::SeqCst);
        }
        if let Ok(mut bound) = self.args.bound_children.lock() {
            bound.insert(id, Arc::new(jid.clone()));
        }
        let write_result = match self.child.as_mut() {
            Some(process) => process.write_line(&line),
            None => Err(io::Error::other("no child")),
        };
        if let Err(error) = write_result {
            let message = format!("JARVIS-Schreibfehler: {error}");
            if let Some(sub) = self.subscribers.remove(&id) {
                self.send_error_to_subscriber(
                    id,
                    &sub,
                    Some(&jid),
                    DispatchEvidence::Unknown,
                    true,
                    true,
                    "bridge_unavailable",
                    &message,
                );
            }
            self.lose_child(&jid, &format!("JARVIS-Verbindung verloren: {error}"));
        }
    }

    fn lose_child(&mut self, lost_jid: &str, message: &str) {
        if let Some(mut process) = self.child.take() {
            process.kill();
        }
        self.lines = None;
        self.set_current_jid(None);
        if let Ok(mut guard) = self.args.status.lock() {
            guard.connected = false;
            guard.last_error = Some(message.to_string());
        }
        let lost_id = Some(lost_jid);
        let drained: Vec<(u32, Sender<Value>)> = self.subscribers.drain().collect();
        for (id, subscriber) in drained {
            self.send_error_to_subscriber(
                id,
                &subscriber,
                lost_id,
                DispatchEvidence::Unknown,
                true,
                true,
                "bridge_unavailable",
                message,
            );
        }
        let before = self.turns.len();
        self.turns
            .retain(|_, record| record.jarvis_instance_id != lost_jid);
        let removed = before.saturating_sub(self.turns.len()) as u32
            + self.args.stats.evicted_turns.swap(0, Ordering::SeqCst);
        if removed > 0 {
            self.args
                .stats
                .active_turns
                .fetch_sub(removed, Ordering::SeqCst);
        }
        if let Ok(mut bound) = self.args.bound_children.lock() {
            bound.retain(|_, value| value.as_str() != lost_jid);
        }
        self.pending_invalidations.retain(|turn| self.turns.contains_key(turn));
    }

    fn invalidate_pending(&mut self, message: &str, code: &str) {
        self.args
            .stats
            .discarded_child_events
            .fetch_add(1, Ordering::SeqCst);
        // Protocol invalidation is itself a sticky uncertainty event, even if
        // no subscriber remains to observe the synthetic error.
        self.args.stats.mark_unconfirmed();
        let jid = self.current_jid();
        let drained: Vec<(u32, Sender<Value>)> = self.subscribers.drain().collect();
        for (id, subscriber) in drained {
            self.send_error_to_subscriber(
                id,
                &subscriber,
                jid.as_deref(),
                DispatchEvidence::Unknown,
                true,
                true,
                code,
                message,
            );
        }
        let mut scheduled = Vec::new();
        if let Some(current) = jid.as_deref() {
            for (turn, record) in self.turns.iter_mut() {
                if record.jarvis_instance_id == current {
                    record.invalidated = true;
                    if !record.cancel_submitted && !record.invalidation_cleanup {
                        record.invalidation_cleanup = true;
                        scheduled.push(*turn);
                    }
                }
            }
        }
        self.pending_invalidations.extend(scheduled);
        self.compact_invalidated();
    }

    /// Bounds memory for invalidated turns without a terminal. Nothing is
    /// claimed about a compacted turn: it gets no tombstone (a later cancel
    /// cannot report `already_terminal`), `unconfirmed` is already sticky and
    /// `activeTurns` keeps counting it until the child is lost.
    fn compact_invalidated(&mut self) {
        let mut invalidated: Vec<u32> = self
            .turns
            .iter()
            .filter(|(_, record)| record.invalidated)
            .map(|(turn, _)| *turn)
            .collect();
        if invalidated.len() <= INVALIDATED_CAPACITY {
            return;
        }
        invalidated.sort_unstable();
        for turn in &invalidated[..invalidated.len() - INVALIDATED_CAPACITY] {
            self.turns.remove(turn);
            self.forget_bound_turn(*turn);
            self.args.stats.evicted_turns.fetch_add(1, Ordering::SeqCst);
        }
        self.pending_invalidations
            .retain(|turn| self.turns.contains_key(turn));
    }

    fn handle_child_line(&mut self, line: &str) {
        let value = match normalize_event_line(line) {
            Ok(value) => value,
            Err(()) => {
                self.invalidate_pending(
                    "JARVIS-Protokollzeile wurde verworfen; Turn-Zustand ist unbestimmt.",
                    "protocol_error",
                );
                return;
            }
        };
        let id_u64 = value.get("id").and_then(Value::as_u64).unwrap_or(0);
        let event = value
            .get("event")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let data = value.get("data").cloned().unwrap_or_else(|| json!({}));
        if id_u64 == 0 || id_u64 > u32::MAX as u64 {
            let partial = data
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("bad_request");
            let message = format!(
                "JARVIS-Fehler mit ungueltiger ID 0/ausserhalb u32 ({partial}); ausstehende Turns sind unbestimmt."
            );
            self.invalidate_pending(&message, "protocol_error");
            return;
        }
        let id = id_u64 as u32;
        let terminal = matches!(event.as_str(), "done" | "error");
        let jid = self.current_jid();
        // Refusal before the first model call (source audit: active -> start -> spawn).
        // Needs a verified binary, the same child that got the ask, and neither start nor delta.
        let rejected = event == "error"
            && matches!(
                data.get("code").and_then(Value::as_str),
                Some("denied" | "privacy_denied")
            )
            && self.child.as_ref().is_some_and(|child| child.provenance_verified())
            && self.turns.get(&id).is_some_and(|record| {
                !record.saw_start
                    && !record.saw_delta
                    && !record.invalidated
                    && jid.as_deref() == Some(record.jarvis_instance_id.as_str())
            });
        let evidence = if rejected {
            DispatchEvidence::RejectedByChild
        } else {
            DispatchEvidence::Unknown
        };
        if let Some(subscriber) = self.subscribers.get(&id).cloned() {
            let event_meta = self.stamp(
                id,
                &event,
                data,
                jid.as_deref(),
                evidence,
                terminal,
                !terminal,
                false,
            );
            if subscriber.send(event_meta).is_err() {
                self.subscribers.remove(&id);
            }
            if terminal {
                self.subscribers.remove(&id);
            }
        }
        if terminal {
            // Turn lifetime is independent of subscriber lifetime. A terminal
            // child event retires a known turn even if its stream already left.
            if let Some(record) = self.turns.remove(&id) {
                self.args.stats.active_turns.fetch_sub(1, Ordering::SeqCst);
                if jid.is_some() {
                    self.remember_retired(
                        id,
                        Some(record.jarvis_instance_id),
                        RetiredKind::Terminal,
                    );
                }
            }
            self.forget_bound_turn(id);
        } else if let Some(record) = self.turns.get_mut(&id) {
            record.saw_start |= event == "start";
            record.saw_delta |= event == "delta";
        }
        if let Ok(mut guard) = self.args.status.lock() {
            guard.connected = true;
            guard.last_error = None;
        }
    }

    fn poll_child_line(&mut self) {
        if self.subscribers.is_empty() && self.turns.is_empty() {
            return;
        }
        let mut got_line = false;
        for index in 0..CHILD_LINES_PER_PASS {
            // Only the first receive waits; the rest of the budget drains what
            // is already queued, so the command queue is never held up.
            let wait = if index == 0 {
                Duration::from_millis(2)
            } else {
                Duration::ZERO
            };
            let received = self.lines.as_ref().map(|rx| rx.recv_timeout(wait));
            match received {
                Some(Ok(line)) => {
                    got_line = true;
                    self.handle_child_line(&line);
                }
                Some(Err(RecvTimeoutError::Disconnected)) => {
                    let jid = self.current_jid().unwrap_or_default();
                    self.lose_child(&jid, "JARVIS-Prozess wurde beendet.");
                    break;
                }
                Some(Err(RecvTimeoutError::Timeout)) | None => break,
            }
        }
        if !got_line && self.lines.is_none() {
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn resolve_cleanup(
        &mut self,
        req: &CleanupReq,
        outcome: CleanupOutcome,
        jarvis_instance_id: Option<String>,
    ) -> bool {
        let resolved = self
            .args
            .stats
            .resolve(req.slot, req.token, req.turn, outcome);
        if resolved {
            if let Some(ack) = &req.ack {
                let _ = ack.send(CleanupAck {
                    outcome,
                    jarvis_instance_id,
                });
            }
        }
        resolved
    }

    fn handle_cleanup(&mut self, req: CleanupReq, assigned_id: Option<u32>) {
        if !self
            .args
            .stats
            .is_pending(req.slot, req.token, req.turn)
        {
            return;
        }
        let current = self.current_jid();
        let mut write_jid: Option<String> = current.clone();
        if let Some(expect_gw) = req.expect_gateway.as_deref() {
            if expect_gw != self.args.gateway_instance_id.as_str() {
                self.resolve_cleanup(
                    &req,
                    CleanupOutcome::SkippedInstanceMismatch,
                    current.clone(),
                );
                return;
            }
        }
        match &req.binding {
            CleanupBinding::StrictInstance(expected) => {
                let expected_jid = if expected.is_empty() {
                    None
                } else {
                    Some(expected.clone())
                };
                // Identity/child validation precedes deduplication.
                match &current {
                    None => {
                        self.resolve_cleanup(
                            &req,
                            CleanupOutcome::SkippedChildAbsent,
                            expected_jid,
                        );
                        return;
                    }
                    Some(actual) if actual != expected => {
                        self.resolve_cleanup(
                            &req,
                            CleanupOutcome::SkippedInstanceMismatch,
                            expected_jid,
                        );
                        return;
                    }
                    Some(_) => {}
                }
                let record_state = self.turns.get(&req.target).map(|record| {
                    (record.jarvis_instance_id.clone(), record.cancel_submitted)
                });
                if let Some((record_jid, cancel_submitted)) = record_state {
                    if record_jid != *expected {
                        self.resolve_cleanup(
                            &req,
                            CleanupOutcome::SkippedInstanceMismatch,
                            expected_jid,
                        );
                        return;
                    }
                    if cancel_submitted {
                        self.resolve_cleanup(
                            &req,
                            CleanupOutcome::DedupSkipped,
                            expected_jid,
                        );
                        return;
                    }
                }
                if let Some(retired) = self.retired_lookup(req.target) {
                    match retired.kind {
                        RetiredKind::Terminal => {
                            let jid = retired.jarvis_instance_id.or(expected_jid);
                            self.resolve_cleanup(&req, CleanupOutcome::AlreadyTerminal, jid);
                            return;
                        }
                        RetiredKind::NotSent => {
                            self.resolve_cleanup(&req, CleanupOutcome::NotDispatched, None);
                            return;
                        }
                    }
                }
            }
            CleanupBinding::TurnBound => {
                let record_state = self.turns.get(&req.target).map(|record| {
                    (
                        record.jarvis_instance_id.clone(),
                        record.cancel_submitted,
                    )
                });
                if let Some((expected, cancel_submitted)) = record_state {
                    match &current {
                        None => {
                            self.resolve_cleanup(
                                &req,
                                CleanupOutcome::SkippedChildAbsent,
                                Some(expected),
                            );
                            return;
                        }
                        Some(actual) if actual != &expected => {
                            self.resolve_cleanup(
                                &req,
                                CleanupOutcome::SkippedInstanceMismatch,
                                Some(expected),
                            );
                            return;
                        }
                        Some(_) => {}
                    }
                    if cancel_submitted {
                        self.resolve_cleanup(
                            &req,
                            CleanupOutcome::DedupSkipped,
                            Some(expected),
                        );
                        return;
                    }
                } else if let Some(retired) = self.retired_lookup(req.target) {
                    match retired.kind {
                        RetiredKind::Terminal => {
                            self.resolve_cleanup(
                                &req,
                                CleanupOutcome::AlreadyTerminal,
                                retired.jarvis_instance_id,
                            );
                            return;
                        }
                        RetiredKind::NotSent => {
                            self.resolve_cleanup(&req, CleanupOutcome::NotDispatched, None);
                            return;
                        }
                    }
                } else {
                    // Missing records alone are not proof of terminal/not-sent:
                    // keep fail-closed uncertainty semantics.
                    let outcome = if current.is_none() {
                        CleanupOutcome::SkippedChildAbsent
                    } else {
                        CleanupOutcome::SkippedInstanceMismatch
                    };
                    self.resolve_cleanup(&req, outcome, current.clone());
                    return;
                }
            }
            CleanupBinding::LegacyWildcard { spawn_if_absent } => {
                if let Some(retired) = self.retired_lookup(req.target) {
                    match retired.kind {
                        RetiredKind::Terminal => {
                            let jid = retired.jarvis_instance_id.or(current.clone());
                            self.resolve_cleanup(&req, CleanupOutcome::AlreadyTerminal, jid);
                            return;
                        }
                        RetiredKind::NotSent => {
                            self.resolve_cleanup(&req, CleanupOutcome::NotDispatched, None);
                            return;
                        }
                    }
                }
                let record_state = self
                    .turns
                    .get(&req.target)
                    .map(|record| (record.jarvis_instance_id.clone(), record.cancel_submitted));
                if let Some((record_jid, true)) = record_state {
                    self.resolve_cleanup(&req, CleanupOutcome::DedupSkipped, Some(record_jid));
                    return;
                }
                if self.child.is_none() {
                    if *spawn_if_absent {
                        if self.spawn_child().is_err() {
                            self.resolve_cleanup(&req, CleanupOutcome::SkippedChildAbsent, None);
                            return;
                        }
                    } else {
                        self.resolve_cleanup(&req, CleanupOutcome::SkippedChildAbsent, None);
                        return;
                    }
                }
                write_jid = self.current_jid();
            }
        }
        let Some(id) = assigned_id else {
            self.resolve_cleanup(&req, CleanupOutcome::SubmitFailed, write_jid);
            return;
        };
        write_jid = write_jid.or_else(|| self.current_jid());
        let line = json!({"op": "cancel", "id": id, "target": req.target}).to_string();
        let write_result = match self.child.as_mut() {
            Some(process) => process.write_line(&line),
            None => Err(io::Error::other("no child")),
        };
        if let Err(error) = write_result {
            let jid = write_jid.unwrap_or_default();
            self.resolve_cleanup(&req, CleanupOutcome::WriteFailed, Some(jid.clone()));
            self.lose_child(&jid, &format!("JARVIS-Schreibfehler: {error}"));
            return;
        }
        if let Some(record) = self.turns.get_mut(&req.target) {
            record.cancel_submitted = true;
        }
        let _ = req.origin.as_str();
        self.resolve_cleanup(&req, CleanupOutcome::Written, write_jid);
    }

    fn process_cleanup_batch(&mut self) {
        let order = self.args.order.clone();
        let next_id = self.args.next_id.clone();
        let stats = self.args.stats.clone();
        let wake_queued = self.args.wake_queued.clone();
        #[cfg(test)]
        if let Some(hook) = &self.args.order_hook {
            hook();
        }
        let guard = match order.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                stats.mark_unconfirmed();
                poisoned.into_inner()
            }
        };
        // Clear the wake flag BEFORE draining the inbox under `order`. A
        // producer always enqueues before its CAS/send, so either this drain
        // sees the request or the producer sees false and queues a new Wake.
        wake_queued.store(false, Ordering::SeqCst);
        let mut requests = Vec::new();
        let drain_inbox = |requests: &mut Vec<CleanupReq>| loop {
            match self.cleanup_rx.try_recv() {
                Ok(req) => requests.push(req),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        };
        drain_inbox(&mut requests);
        #[cfg(test)]
        if let Some(hook) = &self.args.inbox_hook {
            hook();
        }
        // One attempt per invalidation: if `reserve` overflows, the turn stays
        // invalidated, `overflow`/`unconfirmed` stay set and nothing is retried.
        let pending: Vec<u32> = self.pending_invalidations.drain(..).collect();
        for turn in pending {
            let eligible = self
                .turns
                .get(&turn)
                .map(|record| {
                    record.invalidated && !record.cancel_submitted && record.invalidation_cleanup
                })
                .unwrap_or(false);
            if !eligible {
                continue;
            }
            if let Some((slot, token)) = stats.reserve(turn) {
                requests.push(CleanupReq {
                    turn,
                    target: turn,
                    expect_gateway: Some(self.args.gateway_instance_id.clone()),
                    binding: CleanupBinding::TurnBound,
                    origin: CleanupOrigin::Invalidation,
                    slot,
                    token,
                    ack: None,
                });
            }
        }
        let mut queued = Vec::new();
        loop {
            match self.cmd_rx.try_recv() {
                Ok(ManagerCmd::Wake) => {}
                Ok(ManagerCmd::Request {
                    id,
                    line,
                    subscriber,
                    no_spawn,
                }) => queued.push((id, line, subscriber, no_spawn)),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.shutdown = true;
                    break;
                }
            }
        }
        // A Wake consumed above may have accompanied an inbox entry that
        // arrived after the first drain. Re-drain under the same order lock.
        drain_inbox(&mut requests);
        // All request IDs already sent into cmd_rx were allocated under
        // `order`. Assign cleanup IDs only after draining both queues, so every
        // cancel ID is strictly greater than every queued request ID.
        let assigned: Vec<Option<u32>> = requests
            .iter()
            .map(|_| allocate_id(&next_id, &stats).ok())
            .collect();
        drop(guard);
        for (id, line, subscriber, no_spawn) in queued {
            self.handle_request(id, line, subscriber, no_spawn);
        }
        for (req, id) in requests.into_iter().zip(assigned.into_iter()) {
            self.handle_cleanup(req, id);
        }
    }

    fn run(mut self) {
        loop {
            self.process_cleanup_batch();
            if self.shutdown {
                break;
            }
            if self.subscribers.is_empty() && self.turns.is_empty() {
                match self.cmd_rx.recv() {
                    Ok(ManagerCmd::Request {
                        id,
                        line,
                        subscriber,
                        no_spawn,
                    }) => self.handle_request(id, line, subscriber, no_spawn),
                    Ok(ManagerCmd::Wake) => {}
                    Err(_) => break,
                }
            } else {
                self.poll_child_line();
            }
        }
    }
}

impl Drop for ManagerState {
    fn drop(&mut self) {
        // Close the submission lifecycle first. No later submit can enter the
        // inbox without observing closure; reservations already taken are
        // resolved below or by their submitter with the winning outcome.
        self.args.closed.store(true, Ordering::SeqCst);
        let lost_jid = self.current_jid();
        if let Some(mut process) = self.child.take() {
            process.kill();
        }
        self.lines = None;
        self.set_current_jid(None);
        if let Ok(mut guard) = self.args.status.lock() {
            guard.connected = false;
        }
        self.args
            .stats
            .manager_lost
            .store(true, Ordering::SeqCst);
        self.args.stats.unconfirmed.store(true, Ordering::SeqCst);
        while let Ok(req) = self.cleanup_rx.try_recv() {
            if self
                .args
                .stats
                .resolve(req.slot, req.token, req.turn, CleanupOutcome::Lost)
            {
                if let Some(ack) = &req.ack {
                    let _ = ack.send(CleanupAck {
                        outcome: CleanupOutcome::Lost,
                        jarvis_instance_id: lost_jid.clone(),
                    });
                }
            }
        }
        self.args.stats.resolve_all_lost();
        self.args.stats.active_turns.store(0, Ordering::SeqCst);
        self.args.stats.evicted_turns.store(0, Ordering::SeqCst);
        self.turns.clear();
        self.subscribers.clear();
        self.retired.clear();
        self.pending_invalidations.clear();
    }
}

fn continue_spawn_backoff() {
    // No sleeping: the two-second backoff is enforced by `last_spawn_fail`.
}

fn manager_loop(
    args: ManagerArgs,
    cmd_rx: Receiver<ManagerCmd>,
    cleanup_rx: Receiver<CleanupReq>,
) {
    let state = ManagerState {
        args,
        cmd_rx,
        cleanup_rx,
        child: None,
        lines: None,
        subscribers: HashMap::new(),
        turns: HashMap::new(),
        retired: VecDeque::new(),
        pending_invalidations: Vec::new(),
        last_spawn_fail: None,
        last_spawn_error: None,
        shutdown: false,
    };
    state.run();
}

fn normalize_event_line(line: &str) -> Result<Value, ()> {
    if line.is_empty() || line.len() > 1_048_576 {
        return Err(());
    }
    let value: Value = serde_json::from_str(line).map_err(|_| ())?;
    let object = value.as_object().ok_or(())?;
    let id = object.get("id").and_then(Value::as_u64).ok_or(())?;
    if id > u32::MAX as u64 {
        // Never truncate an oversized wire id.
        return Err(());
    }
    let event = object.get("event").and_then(Value::as_str).ok_or(())?;
    if !matches!(event, "start" | "delta" | "done" | "error") {
        return Err(());
    }
    let data = match object.get("data") {
        Some(Value::Object(map)) => Value::Object(map.clone()),
        _ => json!({}),
    };
    Ok(json!({"id": id, "event": event, "data": data}))
}

/// SHA-256 of the manifested JARVIS binary, set by the launcher from the build manifest.
const EXPECTED_SHA256_ENV: &str = "FERRUM_JARVIS_SHA256";

/// Opens the binary so it cannot be written, renamed or deleted while the handle lives,
/// and returns it only if its content has the expected hash.
fn verified_binary(path: &Path, expected: Option<&str>) -> Option<File> {
    let expected = expected?.trim().to_ascii_lowercase();
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    // Elsewhere the file cannot be pinned, so nothing is verified.
    #[cfg(not(windows))]
    return None;
    let mut file = options.open(path).ok()?;
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = vec![0u8; 65536];
    loop {
        match file.read(&mut buffer).ok()? {
            0 => break,
            count => context.update(&buffer[..count]),
        }
    }
    let actual: String = context
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    (actual == expected).then_some(file)
}

struct StdioChild {
    child: Child,
    stdin: std::process::ChildStdin,
    /// Held for the child's lifetime; `None` means unverified provenance.
    pinned: Option<File>,
}

impl JarvisChild for StdioChild {
    fn provenance_verified(&self) -> bool {
        self.pinned.is_some()
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        self.stdin.write_all(line.as_bytes())?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for StdioChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_stdio(config: &JarvisConfig) -> Result<(Box<dyn JarvisChild>, Receiver<String>), String> {
    if !config.enabled {
        return Err(config.disabled_reason());
    }
    let binary = config
        .binary
        .as_ref()
        .ok_or_else(|| config.disabled_reason())?;
    if !binary.is_file() {
        return Err(format!("JARVIS-Binary nicht gefunden: {}", binary.display()));
    }
    // Verified before the start; the handle stays open, so the started file is the hashed one.
    let pinned = verified_binary(binary, std::env::var(EXPECTED_SHA256_ENV).ok().as_deref());
    let mut command = Command::new(binary);
    command
        .env_remove("FERRUM_GATEWAY_TOKEN")
        .env_remove("FERRUM_BRAIN_ENTRY")
        .env_remove("FERRUM_VOICE_TOKEN");
    command.arg("--evolution");
    if config.personal {
        command.arg("--personal");
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("JARVIS-Start fehlgeschlagen: {error}"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "JARVIS stdin nicht verfügbar".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "JARVIS stdout nicht verfügbar".to_string())?;
    let stderr = child.stderr.take();
    let (lines_tx, lines_rx) = mpsc::channel::<String>();
    thread::Builder::new()
        .name("jarvis-stdout".to_string())
        .spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        if line.len() > 1_048_576 || lines_tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .map_err(|error| format!("JARVIS-Leser konnte nicht starten: {error}"))?;
    if let Some(stderr) = stderr {
        thread::Builder::new()
            .name("jarvis-stderr".to_string())
            .spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().take(200).flatten() {
                    eprintln!("[jarvis] {line}");
                }
            })
            .ok();
    }
    Ok((Box::new(StdioChild { child, stdin, pinned }), lines_rx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everyday_questions_map_to_jarvis_intents() {
        assert_eq!(normalize_question("Wie warm ist meine Grafikkarte gerade?"), "Wie warm ist meine Grafikkarte?");
        assert_eq!(normalize_question("  wie sieht es mit meiner CPU aus? "), "Status");
        assert_eq!(normalize_question("Wie warm ist meine Grafikkarte?"), "Wie warm ist meine Grafikkarte?");
        assert!(smalltalk_answer("Erzähl mir einen Witz.", "id-1").is_some());
        assert!(smalltalk_answer("Hey Jarvis, wie geht es dir?", "id-1").is_some());
        assert!(smalltalk_answer("Heijabys, wie geht es dir?", "id-1").is_some());
        assert!(smalltalk_answer("Wie warm ist meine Grafikkarte?", "id-1").is_none());
        assert!(smalltalk_answer("Wie geht es meiner CPU?", "id-1").is_none());
        assert_eq!(normalize_question("Woran arbeiten wir momentan?"), "Woran arbeiten wir momentan?");
    }

    #[test]
    fn stt_mishearings_still_reach_the_right_intent() {
        assert_eq!(normalize_question("Wie wann ist meine Grafikkarte gerade?"), "Wie warm ist meine Grafikkarte?");
        assert_eq!(normalize_question("Wie sieht es mit meine Zipperu aus?"), "Status");
        assert!(smalltalk_answer("Erzählen mir einen Witz.", "id-2").is_some());
        assert!(smalltalk_answer("Erzähl mir bitte noch einen Witz.", "id-2").is_some());
        assert!(smalltalk_answer("Was ist ein Witz?", "id-2").is_none());
        assert!(smalltalk_answer("Wie geht es dir mit der GPU?", "id-2").is_none());
        assert_eq!(normalize_question("Wie stark ist meine CPU ausgelastet?"), "Wie stark ist meine CPU ausgelastet?");
        assert_eq!(normalize_question("Wie heißt meine Grafikkarte?"), "Wie heißt meine Grafikkarte?");
    }

    #[test]
    fn normalize_rejects_unknown_events_and_oversized_ids() {
        assert!(normalize_event_line("not json").is_err());
        assert!(normalize_event_line(r#"{"id":1,"event":"weird","data":{}}"#).is_err());
        assert!(normalize_event_line(r#"{"id":4294967296,"event":"delta","data":{}}"#).is_err());
        let ok = normalize_event_line(r#"{"id":7,"event":"delta","data":{"text":"moin"}}"#).unwrap();
        assert_eq!(ok["id"], 7);
        assert_eq!(ok["event"], "delta");
        assert_eq!(ok["data"]["text"], "moin");
        let missing_data = normalize_event_line(r#"{"id":8,"event":"done"}"#).unwrap();
        assert_eq!(missing_data["data"], json!({}));
    }

    #[test]
    fn disabled_bridge_reports_not_configured() {
        let bridge = JarvisBridge::from_config(&JarvisConfig::default());
        let status = bridge.status_snapshot();
        assert!(!status.configured);
        assert!(!status.connected);
        assert!(matches!(
            bridge.request(json!({"op":"status"}), Duration::from_millis(50)),
            Err(BridgeError::Unavailable(_))
        ));
    }

    // ------------------------------------------------------------ G1-B tests

    use std::sync::Condvar;

    struct TestFake {
        spawns: AtomicU32,
        writes: Mutex<Vec<Value>>,
        cv: Condvar,
        lines_tx: Mutex<Option<Sender<String>>>,
        behavior: Mutex<Arc<dyn Fn(&Value) -> Vec<Value> + Send + Sync>>,
        fail_write: AtomicBool,
        panic_write: AtomicBool,
    }

    impl TestFake {
        fn new(behavior: Arc<dyn Fn(&Value) -> Vec<Value> + Send + Sync>) -> Arc<Self> {
            Arc::new(Self {
                spawns: AtomicU32::new(0),
                writes: Mutex::new(Vec::new()),
                cv: Condvar::new(),
                lines_tx: Mutex::new(None),
                behavior: Mutex::new(behavior),
                fail_write: AtomicBool::new(false),
                panic_write: AtomicBool::new(false),
            })
        }

        fn spawner(self: &Arc<Self>) -> Arc<Spawner> {
            let fake = self.clone();
            Arc::new(move || {
                fake.spawns.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = mpsc::channel::<String>();
                *fake.lines_tx.lock().unwrap() = Some(tx);
                Ok((
                    Box::new(TestChild { fake: fake.clone() }) as Box<dyn JarvisChild>,
                    rx,
                ))
            })
        }

        fn wait_writes(&self, count: usize, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            let mut guard = self.writes.lock().unwrap();
            while guard.len() < count {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return false;
                }
                let (next, result) = self.cv.wait_timeout(guard, remaining).unwrap();
                guard = next;
                if result.timed_out() && guard.len() < count {
                    return false;
                }
            }
            true
        }

        fn cancel_count(&self, target: u32) -> usize {
            self.writes
                .lock()
                .unwrap()
                .iter()
                .filter(|value| value["op"] == "cancel" && value["target"] == target)
                .count()
        }
    }

    struct TestChild {
        fake: Arc<TestFake>,
    }

    impl JarvisChild for TestChild {
        fn write_line(&mut self, line: &str) -> io::Result<()> {
            let request: Value = serde_json::from_str(line)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            self.fake.writes.lock().unwrap().push(request.clone());
            self.fake.cv.notify_all();
            if self.fake.panic_write.load(Ordering::SeqCst) {
                panic!("injected child write panic");
            }
            if self.fake.fail_write.load(Ordering::SeqCst) {
                return Err(io::Error::other("injected partial write"));
            }
            let events = {
                let behavior = self.fake.behavior.lock().unwrap().clone();
                behavior(&request)
            };
            if let Some(tx) = self.fake.lines_tx.lock().unwrap().clone() {
                for event in events {
                    let line = json!({
                        "id": request.get("id").cloned().unwrap_or(json!(0)),
                        "event": event["event"],
                        "data": event["data"]
                    })
                    .to_string();
                    let _ = tx.send(line);
                }
            }
            Ok(())
        }

        fn kill(&mut self) {}
    }

    fn normal_behavior(request: &Value) -> Vec<Value> {
        match request["op"].as_str().unwrap_or("") {
            "ask" => vec![
                json!({"event": "start", "data": {"kind": "local_chat"}}),
                json!({"event": "delta", "data": {"text": "ok"}}),
                json!({"event": "done", "data": {"kind": "local_chat"}}),
            ],
            "cancel" => vec![json!({"event": "done", "data": {}})],
            _ => vec![json!({"event": "done", "data": {"connected": true, "active": null}})],
        }
    }

    fn bridge_with_fake(mode: IdentityMode, fake: &Arc<TestFake>) -> JarvisBridge {
        let config = JarvisConfig {
            enabled: true,
            binary: Some(PathBuf::from("mock-jarvis")),
            personal: false,
            allow_fcc: false,
            identity_mode: mode,
        };
        JarvisBridge::with_spawner(config, fake.spawner())
    }

    fn dummy_manager_io() -> (ManagerIo, Receiver<CleanupReq>, Receiver<ManagerCmd>) {
        let stats = Arc::new(CleanupStats::new());
        let (cmd_tx, cmd_rx) = mpsc::channel::<ManagerCmd>();
        let (cleanup_tx, cleanup_rx) = mpsc::sync_channel::<CleanupReq>(CLEANUP_CAPACITY);
        let io = ManagerIo {
            manager_id: 1,
            cmd_tx,
            cleanup_tx,
            wake_queued: Arc::new(AtomicBool::new(false)),
            closed: Arc::new(AtomicBool::new(false)),
            bound_children: Arc::new(Mutex::new(HashMap::new())),
            stats,
        };
        (io, cleanup_rx, cmd_rx)
    }

    #[test]
    fn cleanup_overflow_is_bounded_and_sticky() {
        let (io, _cleanup_rx, _cmd_rx) = dummy_manager_io();
        for turn in 1..=CLEANUP_CAPACITY as u32 {
            match submit_cleanup(
                &io,
                turn,
                turn,
                None,
                CleanupBinding::LegacyWildcard {
                    spawn_if_absent: false,
                },
                CleanupOrigin::Drop,
                false,
            ) {
                SubmitCleanup::Submitted(_) => {}
                SubmitCleanup::Immediate(outcome) => panic!("unexpected early outcome {outcome:?}"),
            }
        }
        assert_eq!(io.stats.pending.load(Ordering::SeqCst), CLEANUP_CAPACITY as u32);
        let overflow = submit_cleanup(
            &io,
            999,
            999,
            None,
            CleanupBinding::LegacyWildcard {
                spawn_if_absent: false,
            },
            CleanupOrigin::Drop,
            false,
        );
        assert!(matches!(
            overflow,
            SubmitCleanup::Immediate(CleanupOutcome::Overflow)
        ));
        assert!(io.stats.overflow.load(Ordering::SeqCst));
        assert!(io.stats.unconfirmed.load(Ordering::SeqCst));
        assert_eq!(io.stats.pending.load(Ordering::SeqCst), CLEANUP_CAPACITY as u32);
        assert_eq!(io.stats.total.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn inbox_success_then_wake_failure_releases_and_records_exactly_once() {
        let (io, cleanup_rx, cmd_rx) = dummy_manager_io();
        drop(cmd_rx);
        let result = submit_cleanup(
            &io,
            7,
            7,
            None,
            CleanupBinding::LegacyWildcard {
                spawn_if_absent: false,
            },
            CleanupOrigin::Explicit,
            true,
        );
        assert!(matches!(
            result,
            SubmitCleanup::Immediate(CleanupOutcome::SubmitFailed)
        ));
        assert_eq!(io.stats.pending.load(Ordering::SeqCst), 0);
        assert_eq!(io.stats.total.load(Ordering::SeqCst), 1);
        assert!(io.stats.unconfirmed.load(Ordering::SeqCst));
        let req = cleanup_rx.try_recv().expect("inbox retained request");
        assert!(!io.stats.resolve(req.slot, req.token, req.turn, CleanupOutcome::Written));
        assert_eq!(io.stats.total.load(Ordering::SeqCst), 1);
        assert_eq!(io.stats.pending.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn drop_does_not_block_on_held_order_lock_and_cancel_is_written_later() {
        let fake = TestFake::new(Arc::new(|request: &Value| {
            if request["op"] == "ask" {
                Vec::new()
            } else {
                normal_behavior(request)
            }
        }));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let ask = bridge.ask("lock-test", false).unwrap();
        let turn = ask.id;
        assert!(fake.wait_writes(1, Duration::from_secs(2)));
        let order = bridge.inner.order.clone();
        let guard = order.lock().unwrap();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            drop(ask);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("Drop must return while order is held");
        drop(guard);
        handle.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while fake.cancel_count(turn) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(fake.cancel_count(turn), 1);
    }

    #[test]
    fn forced_interleaving_writes_queued_requests_before_cleanup_ids() {
        let fake = TestFake::new(Arc::new(normal_behavior));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let jid = jarvis_identity::new_instance_id();
        let (cmd_tx, cmd_rx) = mpsc::channel::<ManagerCmd>();
        let (cleanup_tx, cleanup_rx) = mpsc::sync_channel::<CleanupReq>(CLEANUP_CAPACITY);
        let (ask_child, ask_lines) = (fake.spawner())().unwrap();
        *bridge.inner.current_jarvis.lock().unwrap() = Some(jid.clone());
        bridge.inner.next_id.store(3, Ordering::SeqCst);
        let (tx1, _rx1) = mpsc::channel();
        let (tx2, _rx2) = mpsc::channel();
        cmd_tx
            .send(ManagerCmd::Request {
                id: 1,
                line: json!({"op":"ask","id":1,"text":"a"}).to_string(),
                subscriber: tx1,
                no_spawn: false,
            })
            .unwrap();
        cmd_tx
            .send(ManagerCmd::Request {
                id: 2,
                line: json!({"op":"ask","id":2,"text":"b"}).to_string(),
                subscriber: tx2,
                no_spawn: false,
            })
            .unwrap();
        let (slot, token) = bridge.inner.cleanup_stats.reserve(9).unwrap();
        cleanup_tx
            .try_send(CleanupReq {
                turn: 9,
                target: 9,
                expect_gateway: Some(bridge.inner.gateway_instance_id.clone()),
                binding: CleanupBinding::StrictInstance(jid.clone()),
                origin: CleanupOrigin::Explicit,
                slot,
                token,
                ack: None,
            })
            .unwrap();
        let state = ManagerState {
            args: ManagerArgs {
                spawner: bridge.inner.spawner.clone(),
                status: bridge.inner.status.clone(),
                gateway_instance_id: bridge.inner.gateway_instance_id.clone(),
                order: bridge.inner.order.clone(),
                next_id: bridge.inner.next_id.clone(),
                stats: bridge.inner.cleanup_stats.clone(),
                current_jarvis: bridge.inner.current_jarvis.clone(),
                wake_queued: Arc::new(AtomicBool::new(false)),
                closed: Arc::new(AtomicBool::new(false)),
                bound_children: Arc::new(Mutex::new(HashMap::new())),
                #[cfg(test)]
                order_hook: None,
                #[cfg(test)]
                inbox_hook: None,
            },
            cmd_rx,
            cleanup_rx,
            child: Some(ask_child),
            lines: Some(ask_lines),
            subscribers: HashMap::new(),
            turns: HashMap::new(),
            retired: VecDeque::new(),
            pending_invalidations: Vec::new(),
            last_spawn_fail: None,
            last_spawn_error: None,
            shutdown: false,
        };
        let mut state = state;
        state.process_cleanup_batch();
        let ids: Vec<u64> = fake
            .writes
            .lock()
            .unwrap()
            .iter()
            .map(|value| value["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(fake.cancel_count(9), 1);
    }

    #[test]
    fn manager_panic_marks_lost_and_restart_uses_new_child_identity() {
        let fake = TestFake::new(Arc::new(normal_behavior));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        fake.panic_write.store(true, Ordering::SeqCst);
        let mut ask = bridge.ask("panic", false).unwrap();
        assert!(fake.wait_writes(1, Duration::from_secs(2)));
        let poll = ask.poll_event(Duration::from_millis(500));
        assert!(poll.is_err());
        assert!(ask.observed_jarvis_instance_id().is_some());
        let status = bridge.cleanup_status();
        assert_eq!(status["managerLost"], true);
        assert_eq!(status["unconfirmed"], true);
        assert_eq!(status["pending"], 0);
        fake.panic_write.store(false, Ordering::SeqCst);
        // The panicked manager thread may still be unwinding. A request that reaches its
        // queue in that window is dropped unexecuted, so submit until a new child exists.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut second = loop {
            let attempt = bridge.ask("after-panic", false);
            let window = Instant::now() + Duration::from_secs(1);
            while fake.spawns.load(Ordering::SeqCst) < 2 && Instant::now() < window {
                thread::sleep(Duration::from_millis(5));
            }
            match attempt {
                Ok(stream) if fake.spawns.load(Ordering::SeqCst) >= 2 => break stream,
                _ => assert!(Instant::now() < deadline, "no new child after the manager panic"),
            }
        };
        assert_eq!(fake.spawns.load(Ordering::SeqCst), 2);
        let mut saw_done = false;
        while let Ok(Some(event)) = second.next_event(Duration::from_secs(2)) {
            if event.event == "done" {
                saw_done = true;
                assert!(event.child_terminal);
                break;
            }
        }
        assert!(saw_done);
    }

    #[test]
    fn checked_id_allocation_exhausts_without_wrap_or_truncation() {
        let fake = TestFake::new(Arc::new(normal_behavior));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        bridge.inner.next_id.store(u32::MAX as u64, Ordering::SeqCst);
        let ask = bridge.ask("last-id", false).unwrap();
        assert_eq!(ask.id, u32::MAX);
        assert!(fake.wait_writes(1, Duration::from_secs(2)));
        let second = bridge.ask("no-id", false);
        assert!(matches!(second, Err(BridgeError::IdSpaceExhausted)));
        assert_eq!(bridge.cleanup_status()["idSpaceExhausted"], true);
        assert!(normalize_event_line("{\"id\":4294967296,\"event\":\"done\",\"data\":{}}").is_err());
    }

    #[test]
    fn timeout_is_not_terminal_and_drop_submits_cleanup() {
        let fake = TestFake::new(Arc::new(|request: &Value| {
            if request["op"] == "ask" {
                Vec::new()
            } else {
                normal_behavior(request)
            }
        }));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let mut ask = bridge.ask("timeout", false).unwrap();
        let turn = ask.id;
        assert!(fake.wait_writes(1, Duration::from_secs(2)));
        ask.deadline = Instant::now();
        let result = ask.next_event(Duration::from_millis(1));
        assert!(matches!(result, Err(BridgeError::Timeout)));
        assert!(ask.finished);
        assert!(!ask.child_terminal);
        drop(ask);
        let deadline = Instant::now() + Duration::from_secs(2);
        while fake.cancel_count(turn) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(fake.cancel_count(turn), 1);
    }

    #[test]
    fn more_than_64_sequential_turns_release_lifecycle_dedup() {
        let fake = TestFake::new(Arc::new(normal_behavior));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        for index in 0..70 {
            let mut ask = bridge.ask(&format!("seq-{index}"), false).unwrap();
            let mut terminal = false;
            while let Ok(Some(event)) = ask.next_event(Duration::from_secs(2)) {
                if event.event == "done" {
                    assert!(event.child_terminal);
                    terminal = true;
                    break;
                }
            }
            assert!(terminal, "turn {index} did not finish");
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while bridge.cleanup_status()["activeTurns"] != 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let status = bridge.cleanup_status();
        assert_eq!(status["activeTurns"], 0);
        assert_eq!(status["pending"], 0);
        assert_eq!(status["overflow"], false);
        assert_eq!(status["unconfirmed"], false);
        assert_eq!(fake.spawns.load(Ordering::SeqCst), 1);
    }

    fn test_manager_args(
        bridge: &JarvisBridge,
        wake_queued: Arc<AtomicBool>,
        closed: Arc<AtomicBool>,
        bound_children: Arc<Mutex<HashMap<u32, Arc<String>>>>,
        order_hook: Option<TestHook>,
        inbox_hook: Option<TestHook>,
    ) -> ManagerArgs {
        ManagerArgs {
            spawner: bridge.inner.spawner.clone(),
            status: bridge.inner.status.clone(),
            gateway_instance_id: bridge.inner.gateway_instance_id.clone(),
            order: bridge.inner.order.clone(),
            next_id: bridge.inner.next_id.clone(),
            stats: bridge.inner.cleanup_stats.clone(),
            current_jarvis: bridge.inner.current_jarvis.clone(),
            wake_queued,
            closed,
            bound_children,
            #[cfg(test)]
            order_hook,
            #[cfg(test)]
            inbox_hook,
        }
    }

    #[test]
    fn hf01_lost_wakeup_barrier_processes_both_cleanups() {
        let fake = TestFake::new(Arc::new(normal_behavior));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let order = bridge.inner.order.clone();
        let guard = order.lock().unwrap();
        let (ready_tx, ready_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let hook = Arc::new(move || {
            let _ = ready_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        });
        let (cmd_tx, cmd_rx) = mpsc::channel::<ManagerCmd>();
        let (cleanup_tx, cleanup_rx) = mpsc::sync_channel::<CleanupReq>(CLEANUP_CAPACITY);
        let wake_queued = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let bound_children = Arc::new(Mutex::new(HashMap::new()));
        let stats = bridge.inner.cleanup_stats.clone();
        let io = ManagerIo {
            manager_id: 777_001,
            cmd_tx,
            cleanup_tx,
            wake_queued: wake_queued.clone(),
            closed: closed.clone(),
            bound_children: bound_children.clone(),
            stats: stats.clone(),
        };
        let args = test_manager_args(
            &bridge,
            wake_queued,
            closed,
            bound_children,
            Some(hook),
            None,
        );
        let state = ManagerState {
            args,
            cmd_rx,
            cleanup_rx,
            child: None,
            lines: None,
            subscribers: HashMap::new(),
            turns: HashMap::new(),
            retired: VecDeque::new(),
            pending_invalidations: Vec::new(),
            last_spawn_fail: None,
            last_spawn_error: None,
            shutdown: false,
        };
        let first = submit_cleanup(
            &io,
            10,
            10,
            None,
            CleanupBinding::LegacyWildcard {
                spawn_if_absent: false,
            },
            CleanupOrigin::Drop,
            false,
        );
        assert!(matches!(first, SubmitCleanup::Submitted(_)));
        let handle = thread::spawn(move || {
            let mut state = state;
            state.process_cleanup_batch();
        });
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("manager reached order barrier");
        let second = submit_cleanup(
            &io,
            11,
            11,
            None,
            CleanupBinding::LegacyWildcard {
                spawn_if_absent: false,
            },
            CleanupOrigin::Drop,
            false,
        );
        assert!(matches!(second, SubmitCleanup::Submitted(_)));
        let _ = release_tx.send(());
        drop(guard);
        handle.join().unwrap();
        assert_eq!(stats.pending.load(Ordering::SeqCst), 0);
        assert_eq!(stats.total.load(Ordering::SeqCst), 2);
        assert!(stats.unconfirmed.load(Ordering::SeqCst));
    }

    #[test]
    fn hf01_redrain_after_wake_drain_processes_late_cleanup() {
        let fake = TestFake::new(Arc::new(normal_behavior));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let (cmd_tx, cmd_rx) = mpsc::channel::<ManagerCmd>();
        let (cleanup_tx, cleanup_rx) = mpsc::sync_channel::<CleanupReq>(CLEANUP_CAPACITY);
        let wake_queued = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let bound_children = Arc::new(Mutex::new(HashMap::new()));
        let stats = bridge.inner.cleanup_stats.clone();
        let io = ManagerIo {
            manager_id: 777_004,
            cmd_tx,
            cleanup_tx,
            wake_queued: wake_queued.clone(),
            closed: closed.clone(),
            bound_children: bound_children.clone(),
            stats: stats.clone(),
        };
        let (drained_tx, drained_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let hook: TestHook = Arc::new(move || {
            let _ = drained_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        });
        let args = test_manager_args(&bridge, wake_queued, closed, bound_children, None, Some(hook));
        let state = ManagerState {
            args,
            cmd_rx,
            cleanup_rx,
            child: None,
            lines: None,
            subscribers: HashMap::new(),
            turns: HashMap::new(),
            retired: VecDeque::new(),
            pending_invalidations: Vec::new(),
            last_spawn_fail: None,
            last_spawn_error: None,
            shutdown: false,
        };
        let first = submit_cleanup(
            &io,
            20,
            20,
            None,
            CleanupBinding::LegacyWildcard {
                spawn_if_absent: false,
            },
            CleanupOrigin::Drop,
            false,
        );
        assert!(matches!(first, SubmitCleanup::Submitted(_)));
        let handle = thread::spawn(move || {
            let mut state = state;
            state.process_cleanup_batch();
            state
        });
        drained_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("manager drained the first inbox batch");
        let second = submit_cleanup(
            &io,
            21,
            21,
            None,
            CleanupBinding::LegacyWildcard {
                spawn_if_absent: false,
            },
            CleanupOrigin::Drop,
            false,
        );
        assert!(matches!(second, SubmitCleanup::Submitted(_)));
        let _ = release_tx.send(());
        // Keep the ManagerState alive across the assertions: dropping it would
        // run the shutdown drain and hide a lost wakeup in this test.
        let _state = handle.join().unwrap();
        assert_eq!(stats.pending.load(Ordering::SeqCst), 0);
        assert_eq!(stats.total.load(Ordering::SeqCst), 2);
        assert!(stats.unconfirmed.load(Ordering::SeqCst));
    }

    #[test]
    fn hf01_manager_shutdown_resolves_reserved_cleanup_exactly_once() {
        let fake = TestFake::new(Arc::new(normal_behavior));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let (cmd_tx, cmd_rx) = mpsc::channel::<ManagerCmd>();
        let (cleanup_tx, cleanup_rx) = mpsc::sync_channel::<CleanupReq>(CLEANUP_CAPACITY);
        let wake_queued = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let bound_children = Arc::new(Mutex::new(HashMap::new()));
        let stats = bridge.inner.cleanup_stats.clone();
        let manager_id = 777_002;
        let io = ManagerIo {
            manager_id,
            cmd_tx,
            cleanup_tx,
            wake_queued: wake_queued.clone(),
            closed: closed.clone(),
            bound_children: bound_children.clone(),
            stats: stats.clone(),
        };
        let (reserved_tx, reserved_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let hook = Arc::new(move || {
            let _ = reserved_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        });
        let hook: TestHook = hook;
        SUBMIT_HOOKS.lock().unwrap().push((manager_id, hook));
        let args = test_manager_args(&bridge, wake_queued, closed, bound_children, None, None);
        let state = ManagerState {
            args,
            cmd_rx,
            cleanup_rx,
            child: None,
            lines: None,
            subscribers: HashMap::new(),
            turns: HashMap::new(),
            retired: VecDeque::new(),
            pending_invalidations: Vec::new(),
            last_spawn_fail: None,
            last_spawn_error: None,
            shutdown: false,
        };
        let io_for_submit = io.clone();
        let handle = thread::spawn(move || {
            submit_cleanup(
                &io_for_submit,
                42,
                42,
                None,
                CleanupBinding::LegacyWildcard {
                    spawn_if_absent: false,
                },
                CleanupOrigin::Explicit,
                true,
            )
        });
        reserved_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cleanup reserved before publication");
        assert_eq!(stats.pending.load(Ordering::SeqCst), 1);
        drop(state);
        assert_eq!(stats.pending.load(Ordering::SeqCst), 0);
        assert_eq!(stats.total.load(Ordering::SeqCst), 1);
        assert!(stats.unconfirmed.load(Ordering::SeqCst));
        let _ = release_tx.send(());
        let result = handle.join().unwrap();
        match result {
            SubmitCleanup::Immediate(CleanupOutcome::Lost) => {}
            SubmitCleanup::Immediate(other) => panic!("unexpected outcome {other:?}"),
            SubmitCleanup::Submitted(_) => panic!("submit must not remain pending"),
        }
        assert_eq!(stats.pending.load(Ordering::SeqCst), 0);
        assert_eq!(stats.total.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn hf01_closed_fence_resolves_reservation_without_enqueue() {
        let fake = TestFake::new(Arc::new(normal_behavior));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let (cmd_tx, cmd_rx) = mpsc::channel::<ManagerCmd>();
        let (cleanup_tx, cleanup_rx) = mpsc::sync_channel::<CleanupReq>(CLEANUP_CAPACITY);
        let stats = bridge.inner.cleanup_stats.clone();
        let io = ManagerIo {
            manager_id: 777_003,
            cmd_tx,
            cleanup_tx,
            wake_queued: Arc::new(AtomicBool::new(false)),
            closed: Arc::new(AtomicBool::new(true)),
            bound_children: Arc::new(Mutex::new(HashMap::new())),
            stats: stats.clone(),
        };
        let result = submit_cleanup(
            &io,
            43,
            43,
            None,
            CleanupBinding::LegacyWildcard {
                spawn_if_absent: false,
            },
            CleanupOrigin::Explicit,
            true,
        );
        assert!(matches!(
            result,
            SubmitCleanup::Immediate(CleanupOutcome::SubmitFailed)
        ));
        assert!(cleanup_rx.try_recv().is_err());
        assert!(cmd_rx.try_recv().is_err());
        assert_eq!(stats.pending.load(Ordering::SeqCst), 0);
        assert_eq!(stats.total.load(Ordering::SeqCst), 1);
        assert!(stats.unconfirmed.load(Ordering::SeqCst));
    }

    #[test]
    fn hf01_cleanup_ack_carries_bound_child_identity() {
        let fake = TestFake::new(Arc::new(normal_behavior));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let old_jid = jarvis_identity::new_instance_id();
        let new_jid = jarvis_identity::new_instance_id();
        *bridge.inner.current_jarvis.lock().unwrap() = Some(old_jid.clone());
        let (_cmd_tx, cmd_rx) = mpsc::channel::<ManagerCmd>();
        let (_cleanup_tx, cleanup_rx) = mpsc::sync_channel::<CleanupReq>(CLEANUP_CAPACITY);
        let wake_queued = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let bound_children = Arc::new(Mutex::new(HashMap::new()));
        let (child, lines) = (fake.spawner())().unwrap();
        let args = test_manager_args(
            &bridge,
            wake_queued,
            closed,
            bound_children,
            None,
            None,
        );
        let mut state = ManagerState {
            args,
            cmd_rx,
            cleanup_rx,
            child: Some(child),
            lines: Some(lines),
            subscribers: HashMap::new(),
            turns: HashMap::new(),
            retired: VecDeque::new(),
            pending_invalidations: Vec::new(),
            last_spawn_fail: None,
            last_spawn_error: None,
            shutdown: false,
        };
        let (slot, token) = state.args.stats.reserve(5).unwrap();
        let (ack_tx, ack_rx) = mpsc::channel::<CleanupAck>();
        let req = CleanupReq {
            turn: 5,
            target: 5,
            expect_gateway: Some(bridge.inner.gateway_instance_id.clone()),
            binding: CleanupBinding::StrictInstance(old_jid.clone()),
            origin: CleanupOrigin::Explicit,
            slot,
            token,
            ack: Some(ack_tx),
        };
        state.handle_cleanup(req, Some(9));
        let ack = ack_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(ack.outcome, CleanupOutcome::Written);
        assert_eq!(ack.jarvis_instance_id.as_deref(), Some(old_jid.as_str()));
        *bridge.inner.current_jarvis.lock().unwrap() = Some(new_jid);
        assert_eq!(ack.jarvis_instance_id.as_deref(), Some(old_jid.as_str()));
        assert_eq!(fake.cancel_count(5), 1);
    }

    // ------------------------------------------------ CA07-G1-B runtime hardening

    /// Manager state with a live fake child that the test drives by hand.
    fn manual_state(
        bridge: &JarvisBridge,
        fake: &Arc<TestFake>,
    ) -> (ManagerState, mpsc::Sender<ManagerCmd>, mpsc::Sender<String>) {
        let (cmd_tx, cmd_rx) = mpsc::channel::<ManagerCmd>();
        let (_cleanup_tx, cleanup_rx) = mpsc::sync_channel::<CleanupReq>(CLEANUP_CAPACITY);
        let (child, _) = (fake.spawner())().unwrap();
        let (line_tx, line_rx) = mpsc::channel::<String>();
        *bridge.inner.current_jarvis.lock().unwrap() = Some(jarvis_identity::new_instance_id());
        let state = ManagerState {
            args: test_manager_args(
                bridge,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(Mutex::new(HashMap::new())),
                None,
                None,
            ),
            cmd_rx,
            cleanup_rx,
            child: Some(child),
            lines: Some(line_rx),
            subscribers: HashMap::new(),
            turns: HashMap::new(),
            retired: VecDeque::new(),
            pending_invalidations: Vec::new(),
            last_spawn_fail: None,
            last_spawn_error: None,
            shutdown: false,
        };
        (state, cmd_tx, line_tx)
    }

    fn ask_request(state: &mut ManagerState, id: u32) -> mpsc::Receiver<Value> {
        let (tx, rx) = mpsc::channel();
        let line = json!({"op":"ask","id":id,"text":"x"}).to_string();
        state.handle_request(id, line, tx, false);
        rx
    }

    #[test]
    fn hardening_invalidated_turns_without_terminal_stay_bounded_and_never_look_idle() {
        let fake = TestFake::new(Arc::new(|_: &Value| Vec::new()));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let (mut state, _cmd, _lines) = manual_state(&bridge, &fake);
        let total = INVALIDATED_CAPACITY as u32 * 3;
        for id in 1..=total {
            let _stream = ask_request(&mut state, id);
            state.handle_child_line("not json");
            state.process_cleanup_batch();
        }
        assert_eq!(state.turns.len(), INVALIDATED_CAPACITY);
        assert_eq!(state.args.bound_children.lock().unwrap().len(), INVALIDATED_CAPACITY);
        assert!(state.pending_invalidations.is_empty());
        assert!(state.retired.is_empty(), "a compacted turn is no positive tombstone");
        let status = bridge.cleanup_status();
        assert_eq!(status["activeTurns"], total);
        assert_eq!(status["unconfirmed"], true);

        let lost = state.current_jid().unwrap();
        state.lose_child(&lost, "gone");
        assert_eq!(bridge.cleanup_status()["activeTurns"], 0);
        assert_eq!(bridge.cleanup_status()["unconfirmed"], true);
    }

    #[test]
    fn hardening_cleanup_overflow_is_sticky_and_never_retried() {
        let fake = TestFake::new(Arc::new(|_: &Value| Vec::new()));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let (mut state, _cmd, _lines) = manual_state(&bridge, &fake);
        let _stream = ask_request(&mut state, 1);
        for turn in 100..100 + CLEANUP_CAPACITY as u32 {
            assert!(bridge.inner.cleanup_stats.reserve(turn).is_some());
        }
        state.handle_child_line("not json");
        for _ in 0..3 {
            state.process_cleanup_batch();
        }
        assert_eq!(fake.cancel_count(1), 0, "no write to the uncertain turn");
        assert!(state.pending_invalidations.is_empty());
        assert!(state.turns.get(&1).is_some_and(|r| r.invalidated && r.invalidation_cleanup));
        let status = bridge.cleanup_status();
        assert_eq!(status["overflow"], true);
        assert_eq!(status["unconfirmed"], true);
        assert_eq!(status["activeTurns"], 1);
    }

    #[test]
    fn hardening_queued_child_lines_are_served_within_a_bounded_budget() {
        let fake = TestFake::new(Arc::new(|_: &Value| Vec::new()));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let (mut state, _cmd, lines) = manual_state(&bridge, &fake);
        let stream = ask_request(&mut state, 1);
        for _ in 0..CHILD_LINES_PER_PASS + 10 {
            lines
                .send(json!({"id":1,"event":"delta","data":{"text":"a"}}).to_string())
                .unwrap();
        }
        state.poll_child_line();
        assert_eq!(stream.try_iter().count(), CHILD_LINES_PER_PASS);
        state.poll_child_line();
        assert_eq!(stream.try_iter().count(), 10);
    }

    #[test]
    fn hardening_child_output_progresses_under_sustained_command_load() {
        let fake = TestFake::new(Arc::new(normal_behavior));
        let bridge = Arc::new(bridge_with_fake(IdentityMode::Strict, &fake));
        let stop = Arc::new(AtomicBool::new(false));
        let producers: Vec<_> = (0..4)
            .map(|_| {
                let (bridge, stop) = (bridge.clone(), stop.clone());
                thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        let _ = bridge.request(json!({"op":"status"}), Duration::from_secs(5));
                    }
                })
            })
            .collect();
        thread::sleep(Duration::from_millis(100));
        let mut worst = Duration::ZERO;
        for _ in 0..20 {
            let started = Instant::now();
            let mut ask = bridge.ask("load", false).unwrap();
            let mut finished = false;
            while let Ok(Some(event)) = ask.next_event(Duration::from_secs(5)) {
                if event.event == "done" {
                    finished = true;
                    break;
                }
            }
            assert!(finished, "child terminal starved by command traffic");
            worst = worst.max(started.elapsed());
        }
        stop.store(true, Ordering::SeqCst);
        for producer in producers {
            producer.join().unwrap();
        }
        println!("worst ask round trip under load: {worst:?}");
        assert!(worst < Duration::from_secs(1), "worst round trip {worst:?}");
    }

    #[test]
    fn hardening_poisoned_order_is_unconfirmed_and_does_not_block_cleanup() {
        // H-F03-04 / K05
        let fake = TestFake::new(Arc::new(normal_behavior));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let (mut state, _cmd, _lines) = manual_state(&bridge, &fake);
        let order = bridge.inner.order.clone();
        let _ = thread::spawn(move || {
            let _guard = order.lock().unwrap();
            panic!("poison order");
        })
        .join();
        state.process_cleanup_batch();
        assert_eq!(bridge.cleanup_status()["unconfirmed"], true);
    }

    #[test]
    fn hardening_drop_during_unwind_submits_cleanup_without_double_panic() {
        // H-F03-10
        let fake = TestFake::new(Arc::new(|_: &Value| Vec::new()));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let ask = bridge.ask("unwind", false).unwrap();
        let turn = ask.id;
        assert!(fake.wait_writes(1, Duration::from_secs(2)));
        let outcome = thread::spawn(move || {
            let _held = ask;
            panic!("unwind with a live stream");
        })
        .join();
        assert!(outcome.is_err());
        let deadline = Instant::now() + Duration::from_secs(2);
        while fake.cancel_count(turn) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(fake.cancel_count(turn), 1);
    }

    #[test]
    fn hardening_explicit_cancel_ack_timeout_is_unconfirmed_without_second_write() {
        // H-F03-13 / H-F03-14: the manager is held off, the caller neither
        // blocks forever nor issues a second cancel.
        let fake = TestFake::new(Arc::new(|_: &Value| Vec::new()));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let ask = bridge.ask("slow", false).unwrap();
        let turn = ask.id;
        assert!(fake.wait_writes(1, Duration::from_secs(2)));
        let order = bridge.inner.order.clone();
        let guard = order.lock().unwrap();
        let started = Instant::now();
        let reply = bridge.cancel(turn);
        assert!(started.elapsed() < Duration::from_secs(2));
        let text = format!("{reply:?}");
        assert!(text.contains("ack_timeout"), "{text}");
        drop(guard);
        let deadline = Instant::now() + Duration::from_secs(2);
        while fake.cancel_count(turn) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(50));
        assert_eq!(fake.cancel_count(turn), 1);
        assert_eq!(bridge.cleanup_status()["unconfirmed"], true);
    }

    #[test]
    fn hardening_cleanup_write_failure_and_absent_child_stay_unconfirmed_and_visible() {
        // K06: neither outcome may look like a completed cancel.
        for (absent, expected) in [(false, "write_failed"), (true, "skipped_child_absent")] {
            let fake = TestFake::new(Arc::new(|_: &Value| Vec::new()));
            let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
            let (mut state, _cmd, _lines) = manual_state(&bridge, &fake);
            let _stream = ask_request(&mut state, 1);
            state.handle_child_line("not json");
            if absent {
                state.child = None;
                *bridge.inner.current_jarvis.lock().unwrap() = None;
            } else {
                fake.fail_write.store(true, Ordering::SeqCst);
            }
            state.process_cleanup_batch();
            let status = bridge.cleanup_status();
            assert_eq!(status["unconfirmed"], true, "{status}");
            assert!(status.to_string().contains(expected), "{status}");
        }
    }

    #[test]
    fn hardening_drop_allocations_are_counted_and_bounded() {
        // K01: the manager is held off so only the dropping thread is measured.
        use crate::test_alloc::count_allocations;
        assert!(count_allocations(|| drop(std::hint::black_box(String::from("probe")))) >= 1);
        let fake = TestFake::new(Arc::new(|_: &Value| Vec::new()));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let asks: Vec<AskStream> = (0..CLEANUP_CAPACITY).map(|_| bridge.ask("x", false).unwrap()).collect();
        assert!(fake.wait_writes(CLEANUP_CAPACITY, Duration::from_secs(5)));
        let order = bridge.inner.order.clone();
        let guard = order.lock().unwrap();
        let counts: Vec<usize> = asks
            .into_iter()
            .map(|ask| count_allocations(|| drop(ask)))
            .collect();
        drop(guard);
        assert_eq!(counts, vec![0; CLEANUP_CAPACITY], "Drop must not allocate");
        assert_eq!(bridge.cleanup_status()["overflow"], false);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hardening_drop_in_tokio_context_does_not_block_the_executor() {
        // K08: the manager cannot take `order`, so a blocking drop would hang.
        let fake = TestFake::new(Arc::new(|_: &Value| Vec::new()));
        let bridge = bridge_with_fake(IdentityMode::Strict, &fake);
        let ask = bridge.ask("tokio", false).unwrap();
        assert!(fake.wait_writes(1, Duration::from_secs(2)));
        let order = bridge.inner.order.clone();
        let guard = order.lock().unwrap();
        let started = Instant::now();
        drop(ask);
        assert!(started.elapsed() < Duration::from_millis(100));
        drop(guard);
    }
}

#[cfg(all(test, windows))]
mod provenance_tests {
    use super::*;

    #[test]
    fn only_the_manifested_binary_is_accepted_and_stays_pinned() {
        let path = std::env::temp_dir().join(format!("ferrum-provenance-{}", std::process::id()));
        std::fs::write(&path, b"abc").unwrap();
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(verified_binary(&path, None).is_none());
        assert!(verified_binary(&path, Some(&"0".repeat(64))).is_none());
        let pinned = verified_binary(&path, Some(hash)).expect("matching hash");
        assert!(std::fs::write(&path, b"other").is_err(), "pinned file must not be writable");
        assert!(std::fs::remove_file(&path).is_err(), "pinned file must not be removable");
        drop(pinned);
        std::fs::remove_file(&path).unwrap();
    }
}
