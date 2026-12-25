//! Cloud routing state for the voice/JARVIS ask path (`/v1/jarvis/ask`).
//!
//! There is deliberately no routing policy here: the decision is made by
//! `routing::plan_route`, the same function `/v1/chat/completions` uses. This
//! module only owns what the ask path additionally needs: the second opt-in,
//! the single active cloud turn (ownership and cancellation) and the bounded
//! context that already went to the cloud.
//!
//! Lock order: the state mutex may be held while dispatching to the child
//! bridge, never the other way round.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use tokio::sync::watch;

use crate::{config::RoutingMode, types::Message};

pub const MAX_CONTEXT_PAIRS: usize = 6;
/// Cloud conversation context is dropped after this idle time.
pub const CONTEXT_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceRoutingConfig {
    /// Second opt-in, in addition to `[routing] cloud_opt_in`.
    pub cloud_opt_in: bool,
    /// Previous cloud exchanges sent again as context (0 disables).
    pub cloud_context_pairs: usize,
    /// Mode a new session starts in; `None` follows `[routing] mode`.
    pub start_mode: Option<RoutingMode>,
    /// Session-wide data consent granted by the owner at process start.
    pub consent_at_start: bool,
}

impl Default for VoiceRoutingConfig {
    fn default() -> Self {
        Self {
            cloud_opt_in: false,
            cloud_context_pairs: 2,
            start_mode: None,
            consent_at_start: false,
        }
    }
}

struct ActiveTurn {
    turn: u32,
    cancel: watch::Sender<bool>,
    done: watch::Receiver<bool>,
}

#[derive(Default)]
struct State {
    reserved: bool,
    local_open: usize,
    active: Option<ActiveTurn>,
    /// User/assistant pairs that already left the machine, oldest first.
    context: Vec<Message>,
    /// The child could not be told about an exchange still in `context`.
    local_copy_missing: bool,
    context_at: Option<Instant>,
    conversation: u64,
    user_forced_local: bool,
    /// Chosen at runtime, never persisted.
    session_mode: Option<RoutingMode>,
    session_consent: Option<bool>,
}

#[derive(Clone, Default)]
pub struct VoiceRouter {
    state: Arc<Mutex<State>>,
}

/// Held from the routing decision on; frees the slot when dropped.
pub struct Reservation {
    router: VoiceRouter,
}

/// A dispatched child turn whose stream is still being relayed.
pub struct LocalTurn {
    router: VoiceRouter,
}

impl Drop for LocalTurn {
    fn drop(&mut self) {
        let mut state = self.router.lock();
        state.local_open = state.local_open.saturating_sub(1);
    }
}

/// The single active cloud turn. Dropping it frees the slot and wakes a
/// waiting cancel. Declare it before the provider stream so that the upstream
/// connection is closed first.
pub struct CloudTurn {
    router: VoiceRouter,
    turn: u32,
    cancel: watch::Receiver<bool>,
    _done: watch::Sender<bool>,
}

impl VoiceRouter {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Poisoning cannot leave the state half-written in a way that would
        // open a cloud route; keep serving.
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Claims the slot before the decision. `None` while another turn holds it.
    pub fn reserve(&self) -> Option<Reservation> {
        let mut state = self.lock();
        if state.reserved {
            return None;
        }
        state.reserved = true;
        Some(Reservation {
            router: self.clone(),
        })
    }

    /// Dispatches a local turn unless a cloud turn owns the slot. A local turn
    /// ends the cloud context chain.
    /// `keep_context`: the turn only refers back to the conversation, so what
    /// the cloud already saw stays available for a later deepening.
    pub fn local_admission<T>(
        &self,
        keep_context: bool,
        dispatch: impl FnOnce() -> T,
    ) -> Option<(T, LocalTurn)> {
        let mut state = self.lock();
        if state.reserved {
            return None;
        }
        if !keep_context {
            state.context.clear();
        }
        let result = dispatch();
        state.local_open += 1;
        let turn = LocalTurn {
            router: self.clone(),
        };
        Some((result, turn))
    }

    pub fn local_turn_open(&self) -> bool {
        self.lock().local_open > 0
    }

    pub fn active_turn(&self) -> Option<u32> {
        self.lock().active.as_ref().map(|active| active.turn)
    }

    /// Signals the cloud turn `target`. The receiver closes once the upstream
    /// stream has been dropped. `None`: no such cloud turn.
    pub fn cancel(&self, target: u32) -> Option<watch::Receiver<bool>> {
        let state = self.lock();
        let active = state.active.as_ref().filter(|active| active.turn == target)?;
        let _ = active.cancel.send(true);
        Some(active.done.clone())
    }

    /// Hands a cloud turn over to the local child under the same turn id.
    /// Cancel takes the same lock, so it either prevents the dispatch or
    /// reaches the child after it.
    pub fn hand_over<T>(&self, turn: CloudTurn, dispatch: impl FnOnce() -> T) -> Option<T> {
        let mut state = self.lock();
        let cancelled = *turn.cancel.borrow();
        state.active = None;
        state.reserved = false;
        state.context.clear();
        let result = (!cancelled).then(dispatch);
        drop(state);
        drop(turn); // slot already freed; drop only wakes a waiting cancel
        result
    }

    pub fn context(&self, pairs: usize) -> (Vec<Message>, u64) {
        let mut state = self.lock();
        let expired = state
            .context_at
            .is_none_or(|at| at.elapsed() > CONTEXT_TTL);
        if expired && !state.context.is_empty() {
            state.context.clear();
        }
        if state.context.is_empty() {
            state.conversation += 1;
        }
        let keep = pairs.min(MAX_CONTEXT_PAIRS) * 2;
        let skip = state.context.len().saturating_sub(keep);
        (state.context[skip..].to_vec(), state.conversation)
    }

    pub fn remember_cloud_exchange(&self, user: &str, assistant: &str) {
        let mut state = self.lock();
        for (role, content) in [("user", user), ("assistant", assistant)] {
            if state.context.is_empty() {
                state.local_copy_missing = false;
            }
            state.context.push(Message {
                role: role.to_string(),
                content: content.to_string(),
            });
        }
        let excess = state.context.len().saturating_sub(MAX_CONTEXT_PAIRS * 2);
        state.context.drain(..excess);
        state.context_at = Some(Instant::now());
    }

    pub fn mark_local_copy_missing(&self) {
        self.lock().local_copy_missing = true;
    }

    pub fn local_copy_missing(&self) -> bool {
        self.lock().local_copy_missing
    }

    pub fn forget_context(&self) {
        self.lock().context.clear();
    }

    /// The user selected LOCAL at runtime: no cloud until they change it.
    pub fn set_user_forced_local(&self, forced: bool) {
        let mut state = self.lock();
        state.user_forced_local = forced;
        if forced {
            state.context.clear();
        }
    }

    pub fn user_forced_local(&self) -> bool {
        self.lock().user_forced_local
    }

    /// Selection made in the interface. A mode choice also lifts the LOCAL
    /// lock set through `/v1/jarvis/mode`; anything that narrows what may
    /// leave the machine drops the cloud context.
    pub fn select(&self, mode: Option<RoutingMode>, consent: Option<bool>) {
        let mut state = self.lock();
        if let Some(mode) = mode {
            state.session_mode = Some(mode);
            state.user_forced_local = false;
        }
        if consent.is_some() {
            state.session_consent = consent;
        }
        if mode == Some(RoutingMode::Local) || consent == Some(false) {
            state.context.clear();
        }
    }

    pub fn session(&self) -> (Option<RoutingMode>, Option<bool>) {
        let state = self.lock();
        (state.session_mode, state.session_consent)
    }




}

impl Reservation {
    pub fn activate(self, turn: u32) -> CloudTurn {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);
        self.router.lock().active = Some(ActiveTurn {
            turn,
            cancel: cancel_tx,
            done: done_rx,
        });
        let router = self.router.clone();
        // The slot now belongs to the turn.
        std::mem::forget(self);
        CloudTurn {
            router,
            turn,
            cancel: cancel_rx,
            _done: done_tx,
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.router.lock().reserved = false;
    }
}

impl CloudTurn {
    pub fn id(&self) -> u32 {
        self.turn
    }

    /// Resolves when this turn is cancelled.
    pub async fn cancelled(&mut self) {
        if self.cancel.wait_for(|cancelled| *cancelled).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for CloudTurn {
    fn drop(&mut self) {
        let mut state = self.router.lock();
        if state.active.as_ref().is_some_and(|active| active.turn == self.turn) {
            state.active = None;
            state.reserved = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancel_before_the_local_fallback_prevents_the_dispatch() {
        let router = VoiceRouter::default();
        let turn = router.reserve().unwrap().activate(7);
        let done = router.cancel(7).expect("active cloud turn");
        assert!(router.hand_over(turn, || panic!("must not dispatch")).is_none());
        assert!(done.has_changed().is_err(), "waiting cancel must be woken");
        assert!(router.active_turn().is_none());
        assert!(router.reserve().is_some(), "slot free again");
    }

    #[test]
    fn hand_over_dispatches_once_and_frees_the_cloud_slot() {
        let router = VoiceRouter::default();
        let turn = router.reserve().unwrap().activate(8);
        assert_eq!(router.hand_over(turn, || 1), Some(1));
        assert!(router.cancel(8).is_none(), "cancel now belongs to the child path");
    }

    #[test]
    fn one_owner_at_a_time_and_bounded_context() {
        let router = VoiceRouter::default();
        let held = router.reserve().unwrap();
        assert!(router.reserve().is_none());
        assert!(router.local_admission(false, || ()).is_none());
        drop(held);
        let (_, open) = router.local_admission(false, || ()).unwrap();
        assert!(router.local_turn_open());
        drop(open);
        assert!(!router.local_turn_open());
        for index in 0..20 {
            router.remember_cloud_exchange(&format!("q{index}"), "a");
        }
        assert_eq!(router.context(99).0.len(), MAX_CONTEXT_PAIRS * 2);
        assert_eq!(router.context(1).0[0].content, "q19");
        assert!(router.context(0).0.is_empty());
    }
}
