//! Controller-wide memory budget and v2 full-duplex asynchronous sliding-window credit flow control.
//!
//! Key v2 improvement:
//! - Both uploads AND downloads use asynchronous `CreditPool` over full-duplex lanes.
//! - The sender never blocks writing to read an acknowledgment; credits arrive continuously
//!   on the reverse duplex thread and wake the writer immediately only if the negotiated
//!   in-flight window is completely full.
use crate::host::TransferProgress;
use crate::platform::MutexExt;
use anyhow::{Result, ensure};
use sfs_protocol::identity::{DEFAULT_BUFFER_MIB, MAX_BUFFER_MIB, MIN_BUFFER_MIB};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

pub const DEFAULT_MIB: u32 = DEFAULT_BUFFER_MIB;
pub const MIN_MIB: u32 = MIN_BUFFER_MIB;
pub const MAX_MIB: u32 = MAX_BUFFER_MIB;
pub const MIB: usize = 1024 * 1024;
pub const MIN_WINDOW: usize = MIN_MIB as usize * MIB;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ScopeKey {
    Cap(usize),
    Session(u64),
}

struct State {
    limit: usize,
    reserved: usize,
    active: usize,
    releases: u64,
    /// Per-session (or per-cap) `(reserved_bytes, active_lanes)` so a high-cap peer
    /// cannot starve a lower-cap peer when the global budget still has room.
    scoped: HashMap<ScopeKey, (usize, usize)>,
}

pub struct Budget {
    state: Mutex<State>,
    available: Condvar,
}

impl Budget {
    pub fn new(mib: u32) -> Self {
        Self {
            state: Mutex::new(State {
                limit: mib.clamp(MIN_MIB, MAX_MIB) as usize * MIB,
                reserved: 0,
                active: 0,
                releases: 0,
                scoped: HashMap::new(),
            }),
            available: Condvar::new(),
        }
    }

    pub fn limit_bytes(&self) -> usize {
        self.state.lock_ok().limit
    }

    pub fn reserved_bytes(&self) -> usize {
        self.state.lock_ok().reserved
    }

    pub fn max_lanes(&self) -> usize {
        (self.state.lock_ok().limit / MIN_WINDOW).max(1)
    }

    pub fn resize(&self, mib: u32) {
        self.state.lock_ok().limit = mib.clamp(MIN_MIB, MAX_MIB) as usize * MIB;
        self.available.notify_all();
    }

    /// Reserve a fair slice of the controller budget for a specific peer session `scope_id`,
    /// bounded by both the global controller budget and that peer's `peer_cap_bytes`.
    pub fn reserve_scoped(
        &self,
        scope_id: u64,
        lanes: usize,
        peer_cap_bytes: usize,
        p: &dyn TransferProgress,
    ) -> Result<Reservation<'_>> {
        let cap = if peer_cap_bytes >= MIN_WINDOW {
            peer_cap_bytes
        } else {
            usize::MAX
        };
        self.reserve_inner(ScopeKey::Session(scope_id), lanes, cap, p)
    }

    /// Reserve a fair slice of the controller budget, optionally capped by the remote peer's
    /// negotiated memory ceiling (`peer_cap_bytes`).
    pub fn reserve_capped(
        &self,
        lanes: usize,
        peer_cap_bytes: usize,
        p: &dyn TransferProgress,
    ) -> Result<Reservation<'_>> {
        let cap = if peer_cap_bytes >= MIN_WINDOW {
            peer_cap_bytes
        } else {
            usize::MAX
        };
        self.reserve_inner(ScopeKey::Cap(cap), lanes, cap, p)
    }

    fn reserve_inner(
        &self,
        scope: ScopeKey,
        lanes: usize,
        cap: usize,
        p: &dyn TransferProgress,
    ) -> Result<Reservation<'_>> {
        loop {
            p.check()?;
            let mut state = self.state.lock_ok();
            let global_free = state.limit.saturating_sub(state.reserved);
            let scope_used = state.scoped.get(&scope).map_or(0, |&(r, _)| r);
            let scope_free = cap.saturating_sub(scope_used);
            let free = global_free.min(scope_free);
            let effective_limit = state.limit.min(cap);
            if free >= MIN_WINDOW {
                let bytes = (effective_limit / lanes.max(1)).max(MIN_WINDOW).min(free);
                state.reserved += bytes;
                state.active += 1;
                let entry = state.scoped.entry(scope).or_insert((0, 0));
                entry.0 += bytes;
                entry.1 += 1;
                return Ok(Reservation {
                    budget: self,
                    releases: state.releases,
                    cap,
                    scope,
                    bytes,
                });
            }
            drop(
                self.available
                    .wait_timeout(state, Duration::from_millis(50)),
            );
        }
    }

    pub fn reserve(&self, lanes: usize, p: &dyn TransferProgress) -> Result<Reservation<'_>> {
        self.reserve_capped(lanes, usize::MAX, p)
    }
}

pub struct Reservation<'a> {
    budget: &'a Budget,
    pub bytes: usize,
    cap: usize,
    scope: ScopeKey,
    releases: u64,
}

impl Reservation<'_> {
    /// Dynamically reclaim memory credits released by sibling lanes that finished earlier.
    pub fn grow(&mut self) -> Option<usize> {
        let mut state = self.budget.state.lock_ok();
        if self.releases == state.releases {
            return None;
        }
        self.releases = state.releases;
        let effective = state.limit.min(self.cap);
        let (scope_used, scope_active) = state.scoped.get(&self.scope).copied().unwrap_or((0, 1));
        let share = effective.saturating_sub(MIN_WINDOW) / scope_active.max(1);
        let global_free = state.limit.saturating_sub(state.reserved);
        let scope_free = self.cap.saturating_sub(scope_used);
        let extra = share
            .saturating_sub(self.bytes)
            .min(global_free)
            .min(scope_free);
        if extra == 0 {
            return None;
        }
        state.reserved += extra;
        if let Some(entry) = state.scoped.get_mut(&self.scope) {
            entry.0 += extra;
        }
        self.bytes += extra;
        Some(self.bytes)
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut state = self.budget.state.lock_ok();
        state.reserved = state.reserved.saturating_sub(self.bytes);
        state.active = state.active.saturating_sub(1);
        if let Some(entry) = state.scoped.get_mut(&self.scope) {
            entry.0 = entry.0.saturating_sub(self.bytes);
            entry.1 = entry.1.saturating_sub(1);
            if entry.0 == 0 && entry.1 == 0 {
                state.scoped.remove(&self.scope);
            }
        }
        state.releases = state.releases.wrapping_add(1);
        drop(state);
        self.budget.available.notify_all();
    }
}

struct CreditState {
    available: usize,
    ceiling: usize,
    closed: bool,
}

/// Thread-safe asynchronous sliding-window byte credit pool for v2 full-duplex lanes.
///
/// The sender writer acquires credits before emitting frames; the concurrent duplex
/// reader deposits `CreditGrant` bytes as soon as the receiver drains data to disk.
pub struct CreditPool {
    state: Mutex<CreditState>,
    changed: Condvar,
}

impl CreditPool {
    pub fn new(initial_window: usize) -> Result<Self> {
        let ceiling = initial_window.clamp(MIN_WINDOW, MAX_MIB as usize * MIB);
        Ok(Self {
            state: Mutex::new(CreditState {
                available: ceiling,
                ceiling,
                closed: false,
            }),
            changed: Condvar::new(),
        })
    }

    pub fn ceiling(&self) -> usize {
        self.state.lock_ok().ceiling
    }

    /// Non-blocking credit acquisition. Returns `false` if the window is currently full
    /// or closed so the caller can flush buffered compressed frames before blocking.
    pub fn try_acquire(&self, bytes: usize) -> bool {
        let mut state = self.state.lock_ok();
        if state.closed {
            return false;
        }
        let need = bytes.min(state.ceiling);
        if state.available >= need {
            state.available -= need;
            true
        } else {
            false
        }
    }

    /// Consume `bytes` of send credit, waiting only when the full window is in flight.
    /// `bytes` is clamped to `ceiling` so a single chunk never deadlocks if ceiling shrinks.
    pub fn acquire(
        &self,
        bytes: usize,
        stopped: &AtomicBool,
        should_cancel: impl Fn() -> bool,
    ) -> Result<()> {
        let mut state = self.state.lock_ok();
        let need = bytes.min(state.ceiling);
        loop {
            ensure!(!should_cancel(), "操作已取消");
            ensure!(
                !state.closed && !stopped.load(Relaxed),
                "联机传输通道已停止"
            );
            if state.available >= need {
                state.available -= need;
                return Ok(());
            }
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Bounded version of `acquire` returning `Ok(true)` if credits were acquired or `Ok(false)`
    /// after `max_wait` so callers can emit data-plane keepalive frames during slow remote verifies.
    pub fn acquire_timeout(
        &self,
        bytes: usize,
        max_wait: Duration,
        stopped: &AtomicBool,
        should_cancel: impl Fn() -> bool,
    ) -> Result<bool> {
        let deadline = std::time::Instant::now() + max_wait;
        let mut state = self.state.lock_ok();
        let need = bytes.min(state.ceiling);
        loop {
            ensure!(!should_cancel(), "操作已取消");
            ensure!(
                !state.closed && !stopped.load(Relaxed),
                "联机传输通道已停止"
            );
            if state.available >= need {
                state.available -= need;
                return Ok(true);
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            let wait = (deadline - now).min(Duration::from_millis(50));
            state = self
                .changed
                .wait_timeout(state, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Deposit asynchronous credits received from peer `CreditGrant` and optionally grow ceiling.
    pub fn grant(&self, bytes_delta: usize, new_ceiling: usize) -> Result<()> {
        let mut state = self.state.lock_ok();
        if new_ceiling > state.ceiling {
            ensure!(
                new_ceiling <= MAX_MIB as usize * MIB,
                "联机传输窗口大小超限"
            );
            let growth = new_ceiling - state.ceiling;
            state.ceiling = new_ceiling;
            state.available = state.available.saturating_add(growth).min(state.ceiling);
        }
        state.available = state
            .available
            .saturating_add(bytes_delta)
            .min(state.ceiling);
        drop(state);
        self.changed.notify_all();
        Ok(())
    }

    /// Locally expand the window (used when controller-side `Reservation::grow()` reclaims credits).
    pub fn grow_local(&self, new_ceiling: usize) {
        let mut state = self.state.lock_ok();
        if new_ceiling > state.ceiling && new_ceiling <= MAX_MIB as usize * MIB {
            let growth = new_ceiling - state.ceiling;
            state.ceiling = new_ceiling;
            state.available = state.available.saturating_add(growth).min(state.ceiling);
            drop(state);
            self.changed.notify_all();
        }
    }

    pub fn close(&self) {
        let mut state = self.state.lock_ok();
        state.closed = true;
        drop(state);
        self.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::SimpleProgress;

    #[test]
    fn shared_budget_honors_resize_release_cap_and_cancellation() {
        let p = SimpleProgress::new();
        let budget = Budget::new(16);
        let first = budget.reserve_capped(2, 12 * MIB, p.as_ref()).unwrap();
        let second = budget.reserve_capped(2, 12 * MIB, p.as_ref()).unwrap();
        assert_eq!(first.bytes + second.bytes, 12 * MIB);
        drop(first);
        drop(second);
        assert_eq!(budget.reserved_bytes(), 0);
        budget.resize(4);
        assert_eq!(budget.reserve(1, p.as_ref()).unwrap().bytes, MIN_WINDOW);
    }

    #[test]
    fn high_cap_peer_does_not_starve_lower_cap_android_peer() {
        let p = SimpleProgress::new();
        let budget = Budget::new(256);

        // Desktop peer (256 MiB cap) reserves 128 MiB across 2 lanes.
        let d1 = budget.reserve_scoped(1, 4, 256 * MIB, p.as_ref()).unwrap();
        let d2 = budget.reserve_scoped(1, 4, 256 * MIB, p.as_ref()).unwrap();
        assert_eq!(d1.bytes + d2.bytes, 128 * MIB);

        // Android peer (48 MiB cap) must still be able to reserve immediately even though
        // global reserved (128 MiB) > 48 MiB, because global free is 128 MiB!
        let a1 = budget.reserve_scoped(2, 4, 48 * MIB, p.as_ref()).unwrap();
        let a2 = budget.reserve_scoped(2, 4, 48 * MIB, p.as_ref()).unwrap();
        assert_eq!(a1.bytes, 12 * MIB);
        assert_eq!(a2.bytes, 12 * MIB);

        // Second independent Android peer (also 48 MiB cap) gets its own 48 MiB scope.
        let b1 = budget.reserve_scoped(3, 2, 48 * MIB, p.as_ref()).unwrap();
        assert_eq!(b1.bytes, 24 * MIB);

        // Legacy `reserve_capped` with distinct caps also avoids starvation.
        let c1 = budget.reserve_capped(4, 32 * MIB, p.as_ref()).unwrap();
        assert_eq!(c1.bytes, 8 * MIB);

        // Growing `a1` after `a2` drops stays within Android's 48 MiB cap.
        let mut a1 = a1;
        drop(a2);
        let grown = a1.grow().unwrap();
        assert!(grown <= 48 * MIB);

        drop((d1, d2, a1, b1, c1));
        assert_eq!(budget.reserved_bytes(), 0);
        assert!(budget.state.lock_ok().scoped.is_empty());
    }

    #[test]
    fn credit_pool_unblocks_writer_asynchronously() {
        let pool = CreditPool::new(MIN_WINDOW).unwrap();
        let stopped = AtomicBool::new(false);
        pool.acquire(MIN_WINDOW, &stopped, || false).unwrap();
        assert!(!pool.try_acquire(1024));
        std::thread::scope(|s| {
            let waiter = s.spawn(|| pool.acquire(1024 * 1024, &stopped, || false));
            std::thread::sleep(Duration::from_millis(20));
            pool.grant(2 * 1024 * 1024, 0).unwrap();
            waiter.join().unwrap().unwrap();
        });
    }
}
