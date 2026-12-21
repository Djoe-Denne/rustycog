//! Scoped invalidation for [`CachedPermissionChecker`](super::CachedPermissionChecker).
//!
//! # Consumer contract
//!
//! 1. Keep current directory and account blocks ahead of the cache. Pass the
//!    original verified subject through every layer. The checker tracks both
//!    the resource and the exact subject on it, plus those same scopes on
//!    **every** ancestor returned by [`PermissionAuthority::dependencies`].
//!    A component can depend on its project and organization. A personal
//!    project need not depend on any organization. Use a resource-wide scope
//!    for public visibility changes, including `user:*` removals. A wildcard
//!    can only request `Read` and never has a stored decision.
//! 2. In the writer transaction advance a durable, never reused generation
//!    for each affected scope. Start at zero. Notify `Committed` after commit.
//!    Send `Projected` only for a durable contiguous watermark: all effects
//!    through that generation are visible to checks and older replays cannot
//!    undo them. The wrapped checker must observe that watermark; another
//!    TTL cache or a lagging replica can violate this requirement. If visibility
//!    cannot be established, leave the fence in place. A timer, queue receipt
//!    or successful publish cannot release it.
//! 3. Own one [`PermissionSubscription`] per checker in the authenticated
//!    reader. Attach after subscribing, before processing queued notifications.
//!    Signal known gaps immediately. Drop the subscription on loss of unknown
//!    extent, reader failure or shutdown. Replace it on reconnect. The SDK
//!    cannot detect a silent transport failure; the reader must detect lag,
//!    malformed delivery and loss of liveness within the revocation budget.
//! 4. Supply a bounded-time writer read for cold scopes, gaps and outstanding
//!    projections. It must include the complete current evidence for the
//!    requested operation. A proven independent grant can still authorize it.
//!    Missing evidence or an unavailable authority denies that operation.
//!    Detached or unprojected decisions are never stored. Normal hits use the
//!    local dependency resolver and local state only.
//!
//! Notifications invalidate cached and in-flight views synchronously. A
//! check that races a change can return `Ok(false)`; its final validation
//! and publication share the notification lock. The SDK cannot retract a
//! decision already returned to a caller. Capacity and TTL bound decision
//! storage. Unused settled scopes retire on growth and during backlog
//! recovery, even when no new scopes arrive. Unacknowledged
//! generations and active scoped disconnects persist independently of TTL;
//! monitor outstanding scopes and reconcile lost acknowledgments.
//!
//! # Examples
//!
//! ```no_run
//! use rustycog_framework::permission::{
//!     CachedPermissionChecker, Permission, PermissionAuthority, PermissionChecker,
//!     PermissionNotification, PermissionScope, ResourceRef, Subject,
//! };
//! use std::{num::NonZeroU64, sync::Arc, time::Duration};
//!
//! async fn consume(
//!     projection: Arc<dyn PermissionChecker>,
//!     writer: Arc<dyn PermissionAuthority>,
//!     organization: ResourceRef,
//!     member: Subject,
//!     generation: NonZeroU64,
//! ) {
//!     let (checker, events) = CachedPermissionChecker::with_invalidation(
//!         projection, Duration::from_secs(15), 10_000, writer,
//!     );
//!     let reader = events.attach(); // Hold for the lifetime of the live subscription.
//!     let scope = PermissionScope::for_subject(organization, &member);
//!     reader.notify(PermissionNotification::Committed { scope: scope.clone(), generation });
//!     let _permitted = checker.check(member, Permission::Write, organization).await;
//!     // Only after the projection worker proves the contiguous watermark:
//!     reader.notify(PermissionNotification::Projected { scope: scope.clone(), generation });
//!     // A known interruption affects only the specified scope and its dependents.
//!     let gap = reader.detach(scope);
//!     // After resubscription, the next access still needs fresh writer evidence.
//!     gap.reconnect();
//!     drop(reader); // Unknown loss: all dependent checks require writer evidence.
//!     let _replacement = events.attach();
//! }
//! ```
//!
//! Build the proof from one current read covering the exact question, its
//! dependencies and grant provenance. In this example `allowed` is the
//! writer's decision, including any independently supported grant:
//!
//! ```
//! use rustycog_framework::permission::{
//!     PermissionProof, PermissionRequest, PermissionScope, RevalidatedDecision, ScopeVersion,
//! };
//! use std::collections::HashMap;
//!
//! fn proof(
//!     answered: PermissionRequest<'_>,
//!     required: &[ScopeVersion],
//!     positions: &HashMap<PermissionScope, (u64, u64)>,
//!     allowed: bool,
//! ) -> Option<PermissionProof> {
//!     let mut versions = Vec::with_capacity(required.len());
//!     for floor in required {
//!         let &(committed, projected) = positions.get(&floor.scope)?;
//!         versions.push(ScopeVersion { scope: floor.scope.clone(), committed, projected });
//!     }
//!     let decision = RevalidatedDecision::Authoritative(allowed);
//!     Some(PermissionProof::new(answered, decision, versions))
//! }
//! ```

use super::{Permission, PrincipalRef, ResourceRef, Subject, SubjectKind};
use crate::rustycog_core::error::DomainError;
use async_trait::async_trait;
use std::num::NonZeroU64;
use uuid::Uuid;

mod cache;
mod state;

pub(super) use cache::ScopedCache;
pub use state::{PermissionGap, PermissionInvalidator, PermissionSubscription};

/// One independent durable generation. No issuer aliasing or UUID fallback.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum PermissionScope {
    /// All decisions on or inherited from this typed resource.
    Resource(ResourceRef),
    /// Only decisions for this exact issuer and subject.
    Principal {
        resource: ResourceRef,
        principal: PrincipalRef,
    },
    /// Only explicit legacy platform subjects with proven provenance.
    LegacyPlatform {
        resource: ResourceRef,
        user_id: Uuid,
    },
}

impl PermissionScope {
    /// Public grants can also authorize signed-in users. A wildcard change
    /// therefore invalidates the resource across subject kinds.
    #[must_use]
    pub fn for_subject(resource: ResourceRef, subject: &Subject) -> Self {
        match &subject.kind {
            SubjectKind::Principal(principal) => Self::Principal {
                resource,
                principal: principal.clone(),
            },
            SubjectKind::LegacyPlatform => Self::LegacyPlatform {
                resource,
                user_id: subject.user_id,
            },
            SubjectKind::Wildcard => Self::Resource(resource),
        }
    }

    #[must_use]
    pub const fn resource(&self) -> ResourceRef {
        match self {
            Self::Resource(resource)
            | Self::Principal { resource, .. }
            | Self::LegacyPlatform { resource, .. } => *resource,
        }
    }
}

/// Trusted, decoded notifications. Only accept known resource types, exact
/// validated principals and the expected authority/store. Treat undecodable
/// notices as delivery loss. No transport or wire format is implied.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PermissionNotification {
    /// Durable narrowing observed after the writer transaction committed.
    Committed {
        scope: PermissionScope,
        generation: NonZeroU64,
    },
    /// Durable projection watermark including every preceding generation.
    Projected {
        scope: PermissionScope,
        generation: NonZeroU64,
    },
    /// A known delivery gap on an otherwise live subscription. For continuing
    /// loss use [`PermissionSubscription::detach`] until delivery resumes.
    Lagged(PermissionScope),
}

/// The complete permission question, including the verified subject kind.
#[derive(Clone, Copy, Debug)]
pub struct PermissionRequest<'a> {
    pub subject: &'a Subject,
    pub action: Permission,
    pub resource: ResourceRef,
}

/// Durable writer and projection positions, both starting at zero.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopeVersion {
    pub scope: PermissionScope,
    pub committed: u64,
    pub projected: u64,
}

/// What the authority could establish for this exact request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RevalidatedDecision {
    /// A current writer decision, accounting for blocks and independent grants.
    Authoritative(bool),
    /// Ask the wrapped checker. Permitted only while attached and fully projected.
    Projection,
}

/// One consistent writer read. Each required scope must appear exactly once,
/// in request order, with `projected <= committed`. Both positions must meet
/// their respective local floors. Unrelated or partial evidence is refused.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PermissionProof {
    subject: Subject,
    action: Permission,
    resource: ResourceRef,
    decision: RevalidatedDecision,
    versions: Vec<ScopeVersion>,
}

impl PermissionProof {
    /// Bind the answer to the operation actually evaluated by the writer.
    /// A valid generation vector for a read cannot certify a write.
    #[must_use]
    pub fn new(
        answered: PermissionRequest<'_>,
        decision: RevalidatedDecision,
        versions: Vec<ScopeVersion>,
    ) -> Self {
        Self {
            subject: answered.subject.clone(),
            action: answered.action,
            resource: answered.resource,
            decision,
            versions,
        }
    }

    fn matches(&self, request: PermissionRequest<'_>) -> bool {
        &self.subject == request.subject
            && self.action == request.action
            && self.resource == request.resource
    }
}

/// Adapter to trusted dependencies and durable authority, supplied at setup.
#[async_trait]
pub trait PermissionAuthority: Send + Sync {
    /// Return all transitive parents in stable order, locally, without I/O.
    /// The target is automatic. `Some(vec![])` asserts no parents. Return
    /// `None` if the complete set is unknown. A change of inheritance must
    /// also advance the directly affected resource's generation. This hook
    /// runs on hits and again before publishing a remote result.
    fn dependencies(&self, request: PermissionRequest<'_>) -> Option<Vec<ResourceRef>>;

    /// Read current generations and grant evidence from the source of truth.
    /// `required` lists lower bounds, never evidence to echo. Reconstruct the
    /// complete durable state even for zero floors (startup or retired state).
    /// When `connected` is false only `Authoritative` can permit the request.
    ///
    /// # Errors
    ///
    /// Return an error if a timely, consistent answer is unavailable. The
    /// checker fails closed and retries the authority on the next access.
    async fn revalidate(
        &self,
        request: PermissionRequest<'_>,
        required: &[ScopeVersion],
        connected: bool,
    ) -> Result<PermissionProof, DomainError>;
}
