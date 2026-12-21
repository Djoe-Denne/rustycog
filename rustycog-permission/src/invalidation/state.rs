use super::{PermissionNotification, PermissionScope, ScopeVersion};
use std::collections::{hash_map::Entry, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

/// Cloneable setup handle for the checker. A new checker starts disconnected.
#[derive(Clone)]
pub struct PermissionInvalidator {
    pub(super) state: Arc<RwLock<Registry>>,
}

impl PermissionInvalidator {
    pub(super) fn new(capacity: u64) -> Self {
        let state = Registry::new(capacity);
        Self {
            state: Arc::new(RwLock::new(state)),
        }
    }

    /// Begin a live subscription, superseding any previous reader. The first
    /// use of each scope must prove the current durable generations again.
    #[must_use]
    pub fn attach(&self) -> PermissionSubscription {
        let session = Arc::new(Session { connected: true });
        if let Ok(mut state) = self.state.write() {
            state.session = session.clone();
        }
        PermissionSubscription {
            handle: self.clone(),
            session,
        }
    }
}

/// A live reader's guard. Dropping it closes its session, even on cancellation.
/// Delayed callbacks and drops from replaced readers have no effect.
pub struct PermissionSubscription {
    handle: PermissionInvalidator,
    session: Arc<Session>,
}

impl PermissionSubscription {
    /// Apply a post-commit notice, projection watermark or scoped loss.
    pub fn notify(&self, notification: PermissionNotification) {
        if let Ok(mut state) = self.handle.state.write() {
            if Arc::ptr_eq(&state.session, &self.session) {
                state.notify(notification);
            }
        }
    }

    /// Stop trusting this scope until its most recent gap is reconnected.
    /// A resource gap also covers all subject-specific notices for it.
    #[must_use]
    pub fn detach(&self, scope: PermissionScope) -> PermissionGap {
        let pause = Arc::new(Pause {
            session: self.session.clone(),
        });
        if let Ok(mut state) = self.handle.state.write() {
            if Arc::ptr_eq(&state.session, &self.session) {
                state.lost(&scope);
                state.clock(scope.clone()).pause = Some(pause.clone());
            }
        }
        PermissionGap {
            handle: self.handle.clone(),
            scope,
            pause,
        }
    }
}

impl Drop for PermissionSubscription {
    fn drop(&mut self) {
        if let Ok(mut state) = self.handle.state.write() {
            if Arc::ptr_eq(&state.session, &self.session) {
                state.session = Arc::new(Session { connected: false });
            }
        }
    }
}

/// A scoped interruption. Losing this token keeps the scope disconnected
/// until a newer detach/reconnect or replacement of the whole subscription.
pub struct PermissionGap {
    handle: PermissionInvalidator,
    scope: PermissionScope,
    pause: Arc<Pause>,
}

impl PermissionGap {
    /// Report restored delivery. This cannot clear a later interruption or
    /// certify the state missed during this one.
    pub fn reconnect(self) {
        let Ok(mut state) = self.handle.state.write() else {
            return;
        };
        if !Arc::ptr_eq(&state.session, &self.pause.session) {
            return;
        }
        if let Some(clock) = state.clocks.get_mut(&self.scope) {
            if clock
                .pause
                .as_ref()
                .is_some_and(|p| Arc::ptr_eq(p, &self.pause))
            {
                clock.pause = None;
                clock.require_proof();
            }
        }
    }
}

// Immutable identities prevent ABA, including disconnected -> live -> disconnected.
struct Session {
    connected: bool,
}

struct Pause {
    session: Arc<Session>,
}

// A cached view can check its own stamps without hashing the principal and
// walking the registry again. A retired stamp can never become current again.
struct Stamp {
    version: ScopeVersion,
    current: AtomicBool,
}

impl Stamp {
    fn new(version: ScopeVersion) -> Self {
        Self {
            version,
            current: AtomicBool::new(true),
        }
    }
}

struct Clock {
    stamp: Arc<Stamp>,
    verified: Option<Arc<Session>>,
    // Resource clocks own this identity; subject clocks remember which
    // resource subscription covered their most recent verification.
    coverage: Arc<()>,
    pause: Option<Arc<Pause>>,
}

impl Clock {
    fn new(scope: PermissionScope) -> Self {
        Self {
            stamp: Arc::new(Stamp::new(ScopeVersion {
                scope,
                committed: 0,
                projected: 0,
            })),
            verified: None,
            coverage: Arc::new(()),
            pause: None,
        }
    }

    fn paused(&self, session: &Arc<Session>) -> bool {
        self.pause
            .as_ref()
            .is_some_and(|pause| Arc::ptr_eq(&pause.session, session))
    }

    fn must_retain(&self, session: &Arc<Session>) -> bool {
        Arc::strong_count(&self.stamp) > 1
            || self.stamp.version.committed > self.stamp.version.projected
            || self.paused(session)
    }

    fn require_proof(&mut self) {
        self.verified = None;
        self.coverage = Arc::new(());
        self.replace(self.stamp.version.clone());
    }

    fn replace(&mut self, version: ScopeVersion) {
        self.stamp.current.store(false, Ordering::Release);
        self.stamp = Arc::new(Stamp::new(version));
    }

    fn commit(&mut self, generation: u64) {
        let version = &self.stamp.version;
        if generation <= version.committed {
            return;
        }
        if generation - version.committed > 1 {
            self.verified = None;
        }
        self.replace(ScopeVersion {
            committed: generation,
            ..version.clone()
        });
    }

    fn project(&mut self, generation: u64) {
        let version = &self.stamp.version;
        if generation <= version.projected {
            return;
        }
        if generation > version.committed {
            // A projection overtook its notice. It invalidates the old decision
            // but cannot establish continuity of the writer stream.
            self.verified = None;
        }
        self.replace(ScopeVersion {
            committed: version.committed.max(generation),
            projected: generation,
            scope: version.scope.clone(),
        });
    }
}

/// The same lock orders notifications, final decisions and cache publication.
/// No holder performs I/O, calls consumer code or suspends while holding it.
pub(super) struct Registry {
    session: Arc<Session>,
    clocks: HashMap<PermissionScope, Clock>,
    sweep_step: usize,
    next_sweep: usize,
}

impl Registry {
    fn new(capacity: u64) -> Self {
        let sweep_step = usize::try_from(capacity).unwrap_or(usize::MAX).max(64);
        Self {
            session: Arc::new(Session { connected: false }),
            clocks: HashMap::new(),
            sweep_step,
            next_sweep: sweep_step,
        }
    }

    fn clock(&mut self, scope: PermissionScope) -> &mut Clock {
        self.clocks
            .entry(scope)
            .or_insert_with_key(|key| Clock::new(key.clone()))
    }

    fn retire_unused(&mut self) {
        if self.clocks.len() < self.next_sweep {
            return;
        }
        // Decisions and in-flight calls pin their exact versions. Never age
        // out a pending narrowing or a disconnect. Retired scopes start cold.
        let session = &self.session;
        self.clocks.retain(|_, clock| clock.must_retain(session));
        self.next_sweep = self.resize_after_retirement();
    }

    fn resize_after_retirement(&mut self) -> usize {
        let live = self.clocks.len();
        let target = live.max(self.sweep_step);
        if self.clocks.capacity() > target.saturating_mul(4) {
            self.clocks.shrink_to(target);
        }
        live.saturating_add(target)
    }

    fn project(&mut self, scope: PermissionScope, generation: u64) {
        let under_pressure = self.clocks.len() >= self.sweep_step;
        let mut entry = match self.clocks.entry(scope) {
            Entry::Occupied(entry) => entry,
            Entry::Vacant(slot) => {
                let clock = Clock::new(slot.key().clone());
                slot.insert_entry(clock)
            }
        };
        entry.get_mut().project(generation);
        // A backlog can drain without any further insertions. Retire this
        // settled scope under pressure instead of waiting for another burst.
        if under_pressure && !entry.get().must_retain(&self.session) {
            entry.remove();
            // Acknowledgments must not defer the scan of unrelated scopes.
            self.next_sweep = self.next_sweep.min(self.resize_after_retirement());
        }
    }

    fn notify(&mut self, notification: PermissionNotification) {
        self.retire_unused();
        match notification {
            PermissionNotification::Committed { scope, generation } => {
                self.clock(scope).commit(generation.get());
            }
            PermissionNotification::Projected { scope, generation } => {
                self.project(scope, generation.get());
            }
            PermissionNotification::Lagged(scope) => self.lost(&scope),
        }
    }

    fn lost(&mut self, scope: &PermissionScope) {
        if let Some(clock) = self.clocks.get_mut(scope) {
            clock.require_proof();
        }
    }

    fn observed_clock(&mut self, scope: PermissionScope) -> &mut Clock {
        if matches!(&scope, PermissionScope::Resource(_)) {
            return self.clock(scope);
        }
        let resource = self.clock(PermissionScope::Resource(scope.resource()));
        let coverage = resource.coverage.clone();
        let clock = self.clock(scope);
        // A resource gap invalidates every dependent view immediately. Recheck
        // each subject lazily: recovering Alice cannot certify Bob's position.
        if !Arc::ptr_eq(&clock.coverage, &coverage) {
            clock.verified = None;
            clock.coverage = coverage;
        }
        clock
    }

    pub(super) fn observe(&mut self, scopes: Vec<PermissionScope>) -> Observation {
        self.retire_unused();
        let session = self.session.clone();
        let mut connected = session.connected;
        let mut ready = true;
        let mut stamps = Vec::with_capacity(scopes.len());
        for scope in scopes {
            let clock = self.observed_clock(scope);
            connected &= !clock.paused(&session);
            ready &= clock.stamp.version.committed == clock.stamp.version.projected
                && clock
                    .verified
                    .as_ref()
                    .is_some_and(|verified| Arc::ptr_eq(verified, &session));
            stamps.push(clock.stamp.clone());
        }
        Observation {
            session,
            connected,
            ready: connected && ready,
            stamps,
        }
    }

    /// Validate the complete reply before advancing any scope. A callback
    /// completed against an obsolete view cannot clear a concurrent fence.
    pub(super) fn accept(&mut self, view: &mut Observation, proof: Vec<ScopeVersion>) -> bool {
        if !view.current(self)
            || proof.len() != view.stamps.len()
            || !proof.iter().zip(&view.stamps).all(|(new, stamp)| {
                let old = &stamp.version;
                new.scope == old.scope
                    && new.committed >= old.committed
                    && new.projected >= old.projected
                    && new.projected <= new.committed
            })
        {
            return false;
        }
        view.ready = view.connected;
        for (new, observed) in proof.into_iter().zip(&mut view.stamps) {
            let Some(clock) = self.clocks.get_mut(&new.scope) else {
                return false;
            };
            view.ready &= new.committed == new.projected;
            if new != observed.version {
                clock.replace(new);
                *observed = clock.stamp.clone();
            }
            if view.connected {
                clock.verified = Some(view.session.clone());
            }
        }
        true
    }
}

pub(super) struct Observation {
    session: Arc<Session>,
    pub(super) connected: bool,
    pub(super) ready: bool,
    stamps: Vec<Arc<Stamp>>,
}

impl Observation {
    pub(super) fn required(&self) -> Vec<ScopeVersion> {
        self.stamps.iter().map(|s| s.version.clone()).collect()
    }

    pub(super) fn current(&self, state: &Registry) -> bool {
        Arc::ptr_eq(&self.session, &state.session)
            && self
                .stamps
                .iter()
                .all(|stamp| stamp.current.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::ResourceRef;
    use std::num::NonZeroU64;
    use uuid::Uuid;

    #[test]
    fn individual_acknowledgments_cannot_postpone_sweeps_of_unrelated_idle_scopes() {
        let mut registry = Registry::new(64);
        let scope = |n| PermissionScope::Resource(ResourceRef::new("project", Uuid::from_u128(n)));
        let generation = NonZeroU64::MIN;
        // Keep 128 pending changes. Resolve one and introduce one per turn;
        // each completed cold read also leaves a separate, unpinned scope.
        for id in 0..128 {
            registry.notify(PermissionNotification::Committed {
                scope: scope(id),
                generation,
            });
        }
        for id in 0..1024 {
            registry.notify(PermissionNotification::Committed {
                scope: scope(id + 128),
                generation,
            });
            drop(registry.observe(vec![scope(10_000 + id)]));
            registry.notify(PermissionNotification::Projected {
                scope: scope(id),
                generation,
            });
        }
        for id in 1024..1152 {
            assert!(registry.clocks.contains_key(&scope(id)));
        }
        assert!(registry.clocks.len() <= 2 * 129);
    }

    #[test]
    fn settling_a_burst_retires_idle_scopes_without_further_growth() {
        let invalidator = PermissionInvalidator::new(64);
        let reader = invalidator.attach();
        let scope = |n| PermissionScope::Resource(ResourceRef::new("project", Uuid::from_u128(n)));
        let generation = NonZeroU64::MIN;
        let _gap = reader.detach(scope(0));
        for id in 1..=4097 {
            reader.notify(PermissionNotification::Committed {
                scope: scope(id),
                generation,
            });
        }
        for id in 1..=4096 {
            reader.notify(PermissionNotification::Projected {
                scope: scope(id),
                generation,
            });
        }
        for _ in 0..64 {
            reader.notify(PermissionNotification::Projected {
                scope: scope(4096),
                generation,
            });
        }
        let state = invalidator.state.read().unwrap();
        assert!(state.clocks.contains_key(&scope(0)));
        assert!(state.clocks.contains_key(&scope(4097)));
        assert!(state.clocks.len() <= state.sweep_step);
        assert!(state.clocks.capacity() <= 4 * state.sweep_step);
    }
}
