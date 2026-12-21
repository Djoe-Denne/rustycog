use super::super::{checker::CacheKey, PermissionChecker, SubjectKind};
use super::state::Observation;
use super::{
    DomainError, Permission, PermissionAuthority, PermissionInvalidator, PermissionRequest,
    PermissionScope, ResourceRef, RevalidatedDecision, Subject,
};
use moka::future::Cache;
use std::sync::{Arc, RwLock};
use std::time::Duration;

struct Decision {
    allowed: bool,
    parents: Vec<ResourceRef>,
    view: Observation,
}

// Moka manages capacity and TTL for slots. Only synchronous publication under
// the registry read lock can put a decision in one. A delayed async insertion
// can therefore neither reinsert stale data nor overwrite a newer decision.
type Slot = Arc<RwLock<Option<Decision>>>;

pub(crate) struct ScopedCache {
    slots: Cache<CacheKey, Slot>,
    enabled: bool,
    authority: Arc<dyn PermissionAuthority>,
    invalidator: PermissionInvalidator,
}

impl ScopedCache {
    pub(crate) fn new(
        ttl: Duration,
        capacity: u64,
        authority: Arc<dyn PermissionAuthority>,
    ) -> (Self, PermissionInvalidator) {
        let invalidator = PermissionInvalidator::new(capacity);
        let cache = Self {
            slots: Cache::builder()
                .time_to_live(ttl)
                .max_capacity(capacity)
                .build(),
            enabled: !ttl.is_zero() && capacity != 0,
            authority,
            invalidator: invalidator.clone(),
        };
        (cache, invalidator)
    }

    pub(crate) async fn check(
        &self,
        inner: &dyn PermissionChecker,
        subject: Subject,
        action: Permission,
        resource: ResourceRef,
    ) -> Result<bool, DomainError> {
        if !valid_subject(&subject, action) {
            return Ok(false);
        }
        let request = PermissionRequest {
            subject: &subject,
            action,
            resource,
        };
        let key =
            (self.enabled && !subject.is_wildcard()).then(|| (subject.clone(), action, resource));
        let slot = match &key {
            Some(key) => self.slots.get(key).await,
            None => None,
        };
        let Some(parents) = self.authority.dependencies(request) else {
            return Ok(false);
        };
        if let Some(hit) = slot.as_ref().and_then(|slot| self.hit(slot, &parents)) {
            return Ok(hit);
        }

        let scopes = scopes_for(request, &parents);
        let mut view = match self.invalidator.state.write() {
            Ok(mut state) => state.observe(scopes),
            Err(_) => return Ok(false),
        };
        let allowed = match self.plan(request, &mut view).await {
            Some(RevalidatedDecision::Authoritative(allowed)) => allowed,
            Some(RevalidatedDecision::Projection) if view.ready => {
                inner.check(subject.clone(), action, resource).await?
            }
            _ => return Ok(false),
        };

        let slot = match (slot, key) {
            (None, Some(key)) if view.ready => {
                if !self.is_current(&view) {
                    return Ok(false);
                }
                Some(self.slots.get_with(key, async { Slot::default() }).await)
            }
            (slot, _) => slot,
        };
        if self.authority.dependencies(request).as_ref() != Some(&parents) {
            return Ok(false);
        }
        Ok(self.publish(slot, parents, view, allowed))
    }

    fn hit(&self, slot: &Slot, parents: &[ResourceRef]) -> Option<bool> {
        let state = self.invalidator.state.read().ok()?;
        let guard = slot.read().ok()?;
        let entry = guard.as_ref()?;
        (entry.parents.as_slice() == parents && entry.view.current(&state)).then_some(entry.allowed)
    }

    fn is_current(&self, view: &Observation) -> bool {
        self.invalidator
            .state
            .read()
            .is_ok_and(|state| view.current(&state))
    }

    async fn plan(
        &self,
        request: PermissionRequest<'_>,
        view: &mut Observation,
    ) -> Option<RevalidatedDecision> {
        if view.ready {
            return Some(RevalidatedDecision::Projection);
        }
        let required = view.required();
        let proof = self
            .authority
            .revalidate(request, &required, view.connected)
            .await
            .ok()?;
        if !proof.matches(request) {
            return None;
        }
        let mut state = self.invalidator.state.write().ok()?;
        state.accept(view, proof.versions).then_some(proof.decision)
    }

    fn publish(
        &self,
        slot: Option<Slot>,
        parents: Vec<ResourceRef>,
        view: Observation,
        allowed: bool,
    ) -> bool {
        let Ok(state) = self.invalidator.state.read() else {
            return false;
        };
        if !view.current(&state) {
            return false;
        }
        if !view.ready {
            return allowed;
        }
        let Some(slot) = slot else {
            return allowed;
        };
        if let Ok(mut entry) = slot.write() {
            *entry = Some(Decision {
                allowed,
                parents,
                view,
            });
        }
        allowed
    }
}

fn valid_subject(subject: &Subject, action: Permission) -> bool {
    match &subject.kind {
        SubjectKind::Principal(principal) => {
            principal.subject == subject.user_id && principal.validate().is_ok()
        }
        SubjectKind::Wildcard => subject.user_id.is_nil() && action == Permission::Read,
        SubjectKind::LegacyPlatform => true,
    }
}

fn scopes_for(request: PermissionRequest<'_>, parents: &[ResourceRef]) -> Vec<PermissionScope> {
    let mut scopes = Vec::with_capacity((parents.len() + 1) * 2);
    for resource in std::iter::once(request.resource).chain(parents.iter().copied()) {
        let all = PermissionScope::Resource(resource);
        if !scopes.contains(&all) {
            scopes.push(all);
            if !request.subject.is_wildcard() {
                scopes.push(PermissionScope::for_subject(resource, request.subject));
            }
        }
    }
    scopes
}
