//! Synthetic writer, projection and stream. No sleeps, network or real identities.

use super::{
    CachedPermissionChecker, Permission, PermissionAuthority, PermissionChecker,
    PermissionInvalidator, PermissionNotification, PermissionProof, PermissionRequest,
    PermissionScope, PermissionSubscription, PrincipalPolicy, PrincipalRef, ResourceRef,
    RevalidatedDecision, ScopeVersion, Subject,
};
use crate::rustycog_core::error::DomainError;
use async_trait::async_trait;
use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use uuid::Uuid;

const ORG: ResourceRef = ResourceRef::new("organization", Uuid::from_u128(1));
const OTHER: ResourceRef = ResourceRef::new("organization", Uuid::from_u128(2));
const PROJECT: ResourceRef = ResourceRef::new("project", Uuid::from_u128(3));
const COMPONENT: ResourceRef = ResourceRef::new("component", Uuid::from_u128(4));
const PERSONAL: ResourceRef = ResourceRef::new("project", Uuid::from_u128(1));
const USER: Uuid = Uuid::from_u128(5);

fn principal(issuer: &str) -> Subject {
    principal_with_id(issuer, USER)
}

fn principal_with_id(issuer: &str, user: Uuid) -> Subject {
    let policy = PrincipalPolicy::new("https://platform.example/iam", false).unwrap();
    Subject::from_principal(PrincipalRef::new(issuer, user).unwrap(), &policy).unwrap()
}

fn member() -> Subject {
    principal("https://a.example/iam")
}

fn committed(scope: &PermissionScope, generation: u64) -> PermissionNotification {
    PermissionNotification::Committed {
        scope: scope.clone(),
        generation: NonZeroU64::new(generation).unwrap(),
    }
}

fn projected(scope: &PermissionScope, generation: u64) -> PermissionNotification {
    PermissionNotification::Projected {
        scope: scope.clone(),
        generation: NonZeroU64::new(generation).unwrap(),
    }
}

#[derive(Default)]
struct Gate {
    reached: Notify,
    release: Notify,
}

impl Gate {
    async fn wait(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.reached.notified())
            .await
            .expect("the check did not reach the selected await point");
    }
}

#[derive(Default)]
struct NextCall(Mutex<Option<Arc<Gate>>>);

impl NextCall {
    fn block(&self) -> Arc<Gate> {
        let gate = Arc::new(Gate::default());
        *self.0.lock().unwrap() = Some(gate.clone());
        gate
    }

    async fn finish(&self) {
        let gate = self.0.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.reached.notify_one();
            gate.release.notified().await;
        }
    }
}

struct Projection {
    calls: AtomicUsize,
    allow: AtomicBool,
    fail: AtomicBool,
    next: NextCall,
}

#[async_trait]
impl PermissionChecker for Projection {
    async fn check(
        &self,
        _subject: Subject,
        _action: Permission,
        _resource: ResourceRef,
    ) -> Result<bool, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let decision = self.allow.load(Ordering::SeqCst);
        self.next.finish().await;
        if self.fail.load(Ordering::SeqCst) {
            return Err(DomainError::invalid_input(
                "synthetic projection unavailable",
            ));
        }
        Ok(decision)
    }
}

#[derive(Clone, Copy)]
enum Answer {
    Projection,
    Current(bool),
    ReadOnly,
    Unavailable,
    Missing,
    Duplicate,
    Foreign,
    WrongAction,
    WrongSubject,
    WrongResource,
    Impossible,
}

struct Authority {
    calls: AtomicUsize,
    versions: Mutex<HashMap<PermissionScope, (u64, u64)>>,
    answer: Mutex<Answer>,
    unresolved: AtomicBool,
    next: NextCall,
    on_resolution: Mutex<Option<(Arc<PermissionSubscription>, PermissionNotification)>>,
}

impl Authority {
    fn set(&self, scope: &PermissionScope, committed: u64, projected: u64) {
        self.versions
            .lock()
            .unwrap()
            .insert(scope.clone(), (committed, projected));
    }

    fn respond(&self, answer: Answer) {
        *self.answer.lock().unwrap() = answer;
    }

    fn proof(
        &self,
        request: PermissionRequest<'_>,
        required: &[ScopeVersion],
    ) -> Result<PermissionProof, DomainError> {
        let durable = self.versions.lock().unwrap();
        let mut versions: Vec<_> = required
            .iter()
            .map(|required| {
                let (committed, projected) =
                    durable.get(&required.scope).copied().unwrap_or_default();
                ScopeVersion {
                    scope: required.scope.clone(),
                    committed,
                    projected,
                }
            })
            .collect();
        let answer = *self.answer.lock().unwrap();
        match answer {
            Answer::Unavailable => return Err(DomainError::invalid_input("authority unavailable")),
            Answer::Missing => {
                versions.pop();
            }
            Answer::Duplicate => versions[1] = versions[0].clone(),
            Answer::Foreign => versions[0].scope = PermissionScope::Resource(OTHER),
            Answer::Impossible => versions[0].projected = versions[0].committed + 1,
            _ => (),
        }
        let decision = match answer {
            Answer::Projection => RevalidatedDecision::Projection,
            Answer::Current(allowed) => RevalidatedDecision::Authoritative(allowed),
            Answer::ReadOnly => RevalidatedDecision::Authoritative(
                request.action == Permission::Read
                    && request.subject == &member()
                    && request.resource == PROJECT,
            ),
            _ => RevalidatedDecision::Authoritative(true),
        };
        let other_issuer;
        let answered = match answer {
            Answer::WrongAction => PermissionRequest {
                action: Permission::Write,
                ..request
            },
            Answer::WrongSubject => {
                other_issuer = principal("https://b.example/iam");
                PermissionRequest {
                    subject: &other_issuer,
                    ..request
                }
            }
            Answer::WrongResource => PermissionRequest {
                resource: PROJECT,
                ..request
            },
            _ => request,
        };
        Ok(PermissionProof::new(answered, decision, versions))
    }
}

#[async_trait]
impl PermissionAuthority for Authority {
    fn dependencies(&self, request: PermissionRequest<'_>) -> Option<Vec<ResourceRef>> {
        let delivery = self.on_resolution.lock().unwrap().take();
        if let Some((reader, notification)) = delivery {
            reader.notify(notification);
        }
        if self.unresolved.load(Ordering::SeqCst) {
            return None;
        }
        Some(if request.resource == COMPONENT {
            vec![PROJECT, ORG]
        } else if request.resource == PROJECT {
            vec![ORG]
        } else {
            vec![]
        })
    }

    async fn revalidate(
        &self,
        request: PermissionRequest<'_>,
        required: &[ScopeVersion],
        _connected: bool,
    ) -> Result<PermissionProof, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let result = self.proof(request, required);
        self.next.finish().await;
        result
    }
}

struct Replica {
    checker: Arc<CachedPermissionChecker>,
    authority: Arc<Authority>,
    projection: Arc<Projection>,
    invalidator: PermissionInvalidator,
    stream: PermissionSubscription,
}

impl Replica {
    fn new() -> Self {
        Self::with_ttl(Duration::from_secs(60))
    }

    fn with_ttl(ttl: Duration) -> Self {
        let authority = Arc::new(Authority {
            calls: AtomicUsize::new(0),
            versions: Mutex::default(),
            answer: Mutex::new(Answer::Projection),
            unresolved: AtomicBool::new(false),
            next: NextCall::default(),
            on_resolution: Mutex::default(),
        });
        let projection = Arc::new(Projection {
            calls: AtomicUsize::new(0),
            allow: AtomicBool::new(true),
            fail: AtomicBool::new(false),
            next: NextCall::default(),
        });
        let (checker, invalidator) = CachedPermissionChecker::with_invalidation(
            projection.clone(),
            ttl,
            128,
            authority.clone(),
        );
        let stream = invalidator.attach();
        Self {
            checker: Arc::new(checker),
            authority,
            projection,
            invalidator,
            stream,
        }
    }

    async fn read(&self, subject: Subject, resource: ResourceRef) -> bool {
        self.checker
            .check(subject, Permission::Read, resource)
            .await
            .unwrap()
    }

    fn start_read(&self, subject: Subject, resource: ResourceRef) -> tokio::task::JoinHandle<bool> {
        let checker = self.checker.clone();
        tokio::spawn(async move {
            checker
                .check(subject, Permission::Read, resource)
                .await
                .unwrap()
        })
    }

    fn calls(&self) -> (usize, usize) {
        (
            self.projection.calls.load(Ordering::SeqCst),
            self.authority.calls.load(Ordering::SeqCst),
        )
    }
}

#[tokio::test]
async fn commit_fences_a_warm_hit_on_every_replica_until_projection_is_proven() {
    let scope = PermissionScope::for_subject(ORG, &member());
    let replicas = [Replica::new(), Replica::new()];
    for replica in &replicas {
        assert!(replica.read(member(), PROJECT).await);
        let warm = replica.calls();
        assert!(replica.read(member(), PROJECT).await);
        assert_eq!(replica.calls(), warm);
        replica.authority.set(&scope, 1, 0);
        replica.stream.notify(committed(&scope, 1));
    }
    for replica in &replicas {
        assert!(!replica.read(member(), PROJECT).await);
        assert_eq!(replica.calls().0, 1, "the projection still permits access");
        replica.authority.respond(Answer::Current(true));
        assert!(replica.read(member(), PROJECT).await, "independent grant");
        replica.authority.respond(Answer::Current(false));
        assert!(!replica.read(member(), PROJECT).await, "no cached override");
        replica.projection.allow.store(false, Ordering::SeqCst);
        replica.authority.set(&scope, 1, 1);
        replica.stream.notify(projected(&scope, 1));
        replica.authority.respond(Answer::Unavailable);
        assert!(!replica.read(member(), PROJECT).await);
        assert_eq!(replica.calls().0, 2);
    }
}

#[tokio::test]
async fn late_projected_allow_cannot_return_or_replace_a_newer_cached_denial() {
    let replica = Replica::new();
    let gate = replica.projection.next.block();
    let stale = replica.start_read(member(), COMPONENT);
    gate.wait().await;
    let scope = PermissionScope::for_subject(ORG, &member());
    replica.stream.notify(committed(&scope, 1));
    replica.projection.allow.store(false, Ordering::SeqCst);
    replica.stream.notify(projected(&scope, 1));
    replica.authority.set(&scope, 1, 1);
    assert!(!replica.read(member(), COMPONENT).await);
    gate.release.notify_one();
    assert!(!stale.await.unwrap(), "late allow escaped its generation");
    replica.projection.allow.store(true, Ordering::SeqCst);
    assert!(!replica.read(member(), COMPONENT).await);
    assert_eq!(replica.calls().0, 2, "fresh denial must still be cached");
}

#[tokio::test]
async fn late_allow_during_projection_lag_cannot_seed_the_next_generation() {
    let replica = Replica::new();
    let gate = replica.projection.next.block();
    let late = replica.start_read(member(), PROJECT);
    gate.wait().await;
    let scope = PermissionScope::Resource(PROJECT);
    replica.authority.set(&scope, 1, 0);
    replica.stream.notify(committed(&scope, 1));
    gate.release.notify_one();
    assert!(!late.await.unwrap());
    assert!(!replica.read(member(), PROJECT).await);
    replica.projection.allow.store(false, Ordering::SeqCst);
    replica.stream.notify(projected(&scope, 1));
    assert!(!replica.read(member(), PROJECT).await);
    assert_eq!(replica.calls().0, 2);
}

#[tokio::test]
async fn issuer_member_resource_type_and_ancestor_boundaries_are_independent() {
    let replica = Replica::new();
    let other_issuer = principal("https://b.example/iam");
    let other_member = principal_with_id("https://a.example/iam", Uuid::from_u128(6));
    let unaffected = [
        (member(), OTHER),
        (member(), PERSONAL),
        (other_issuer, PROJECT),
        (other_member, COMPONENT),
        (Subject::new(USER), ORG),
        (principal("https://platform.example/iam"), COMPONENT),
    ];
    for (subject, resource) in &unaffected {
        assert!(replica.read(subject.clone(), *resource).await);
    }
    for target in [ORG, PROJECT, COMPONENT] {
        assert!(replica.read(member(), target).await);
    }
    let scope = PermissionScope::for_subject(ORG, &member());
    replica.authority.respond(Answer::Unavailable);
    replica.projection.allow.store(false, Ordering::SeqCst);
    replica.stream.notify(committed(&scope, 1));
    let before = replica.calls();
    for (subject, resource) in unaffected {
        assert!(replica.read(subject, resource).await);
    }
    assert_eq!(replica.calls(), before);
    for target in [ORG, PROJECT, COMPONENT] {
        assert!(!replica.read(member(), target).await);
    }
}

#[tokio::test]
async fn unrelated_churn_does_not_cancel_an_in_flight_decision() {
    let replica = Replica::new();
    let gate = replica.projection.next.block();
    let check = replica.start_read(member(), PERSONAL);
    gate.wait().await;
    let scope = PermissionScope::Resource(ORG);
    for generation in 1..=16 {
        replica.stream.notify(committed(&scope, generation));
        replica.stream.notify(projected(&scope, generation));
    }
    gate.release.notify_one();
    assert!(check.await.unwrap());
    replica.authority.respond(Answer::Unavailable);
    replica.projection.allow.store(false, Ordering::SeqCst);
    assert!(replica.read(member(), PERSONAL).await);
    assert_eq!(replica.calls(), (1, 1));
}

#[tokio::test]
async fn wildcard_never_caches_but_obeys_visibility_and_in_flight_fences() {
    let replica = Replica::new();
    assert!(!replica
        .checker
        .check(Subject::wildcard(), Permission::Write, PROJECT)
        .await
        .unwrap());
    assert_eq!(replica.calls(), (0, 0));
    assert!(replica.read(Subject::wildcard(), PROJECT).await);
    replica.projection.allow.store(false, Ordering::SeqCst);
    assert!(!replica.read(Subject::wildcard(), PROJECT).await);
    replica.projection.allow.store(true, Ordering::SeqCst);
    assert!(replica.read(member(), PROJECT).await);
    let gate = replica.projection.next.block();
    let stale = replica.start_read(Subject::wildcard(), PROJECT);
    gate.wait().await;
    let scope = PermissionScope::for_subject(PROJECT, &Subject::wildcard());
    assert_eq!(scope, PermissionScope::Resource(PROJECT));
    replica.authority.set(&scope, 1, 0);
    replica.stream.notify(committed(&scope, 1));
    gate.release.notify_one();
    assert!(!stale.await.unwrap());
    assert!(!replica.read(Subject::wildcard(), PROJECT).await);
    assert!(!replica.read(member(), PROJECT).await);
    assert_eq!(replica.calls().0, 4);
}

#[tokio::test]
async fn duplicate_and_delayed_notifications_cannot_release_or_churn_a_newer_generation() {
    let replica = Replica::new();
    let scope = PermissionScope::Resource(ORG);
    assert!(replica.read(member(), PROJECT).await);
    replica.stream.notify(committed(&scope, 1));
    replica.stream.notify(committed(&scope, 2));
    replica.stream.notify(projected(&scope, 1));
    replica.stream.notify(committed(&scope, 1));
    replica.authority.set(&scope, 2, 1);
    assert!(!replica.read(member(), PROJECT).await);
    replica.authority.set(&scope, 2, 2);
    replica.stream.notify(projected(&scope, 2));
    assert!(replica.read(member(), PROJECT).await);
    let before = replica.calls();
    replica.stream.notify(projected(&scope, 2));
    replica.stream.notify(committed(&scope, 2));
    replica.stream.notify(projected(&scope, 1));
    replica.authority.respond(Answer::Unavailable);
    replica.projection.allow.store(false, Ordering::SeqCst);
    assert!(replica.read(member(), PROJECT).await);
    assert_eq!(replica.calls(), before);
}

#[tokio::test]
async fn acknowledgment_before_commit_and_generation_gaps_require_the_writer() {
    let replica = Replica::new();
    let scope = PermissionScope::Resource(PROJECT);
    assert!(replica.read(member(), PROJECT).await);
    replica.stream.notify(projected(&scope, 1));
    replica.stream.notify(committed(&scope, 1));
    replica.authority.respond(Answer::Unavailable);
    assert!(!replica.read(member(), PROJECT).await);
    replica.authority.set(&scope, 1, 1);
    replica.authority.respond(Answer::Projection);
    assert!(replica.read(member(), PROJECT).await);
    replica.stream.notify(committed(&scope, 3));
    replica.stream.notify(projected(&scope, 3));
    replica.authority.respond(Answer::Current(true));
    assert!(!replica.read(member(), PROJECT).await, "stale writer proof");
    replica.authority.set(&scope, 3, 3);
    assert!(replica.read(member(), PROJECT).await);
}

#[tokio::test]
async fn missing_ack_recovers_only_from_complete_monotone_durable_evidence() {
    let replica = Replica::new();
    let scope = PermissionScope::Resource(ORG);
    assert!(replica.read(member(), COMPONENT).await);
    replica.stream.notify(committed(&scope, 1));
    replica.authority.respond(Answer::Current(true));
    assert!(!replica.read(member(), COMPONENT).await);
    replica.authority.set(&scope, 1, 0);
    for bad in [
        Answer::Unavailable,
        Answer::Missing,
        Answer::Duplicate,
        Answer::Foreign,
        Answer::WrongAction,
        Answer::WrongSubject,
        Answer::WrongResource,
        Answer::Impossible,
        Answer::Projection,
    ] {
        replica.authority.respond(bad);
        assert!(!replica.read(member(), COMPONENT).await);
    }
    assert_eq!(replica.calls().0, 1);
    replica.authority.set(&scope, 1, 1);
    assert!(replica.read(member(), COMPONENT).await);
    let before = replica.calls();
    replica.authority.respond(Answer::Unavailable);
    replica.projection.allow.store(false, Ordering::SeqCst);
    assert!(replica.read(member(), COMPONENT).await);
    assert_eq!(replica.calls(), before, "restored steady state");
}

#[tokio::test]
async fn scoped_gap_requires_authority_through_reconnect_without_flushing_other_tenants() {
    let replica = Replica::new();
    for resource in [PROJECT, OTHER, PERSONAL] {
        assert!(replica.read(member(), resource).await);
    }
    let scope = PermissionScope::Resource(ORG);
    let gap = replica.stream.detach(scope.clone());
    replica.authority.respond(Answer::Unavailable);
    assert!(!replica.read(member(), PROJECT).await);
    replica.authority.respond(Answer::Current(true));
    assert!(replica.read(member(), PROJECT).await);
    replica.authority.respond(Answer::Projection);
    assert!(!replica.read(member(), PROJECT).await, "still disconnected");
    replica.authority.respond(Answer::Unavailable);
    gap.reconnect();
    assert!(!replica.read(member(), PROJECT).await);
    let before = replica.calls();
    replica.projection.allow.store(false, Ordering::SeqCst);
    assert!(replica.read(member(), OTHER).await);
    assert!(replica.read(member(), PERSONAL).await);
    assert_eq!(before, replica.calls());
    replica.authority.set(&scope, 2, 1);
    replica.authority.respond(Answer::Projection);
    assert!(!replica.read(member(), PROJECT).await);
    assert_eq!(replica.calls().0, 3);
}

#[tokio::test]
async fn stale_reconnect_cannot_restore_an_overlapping_disconnect() {
    let replica = Replica::new();
    let scope = PermissionScope::Resource(ORG);
    assert!(replica.read(member(), ORG).await);
    let first = replica.stream.detach(scope.clone());
    let second = replica.stream.detach(scope);
    first.reconnect();
    assert!(!replica.read(member(), ORG).await);
    second.reconnect();
    assert!(replica.read(member(), ORG).await);
}

#[tokio::test]
async fn lag_for_one_parent_does_not_certify_another_subject_or_flush_a_sibling() {
    let replica = Replica::new();
    let second = principal("https://b.example/iam");
    assert!(replica.read(member(), PROJECT).await);
    assert!(replica.read(second.clone(), PROJECT).await);
    assert!(replica.read(member(), PERSONAL).await);
    let scope = PermissionScope::Resource(ORG);
    replica.stream.notify(PermissionNotification::Lagged(scope));
    let hidden = PermissionScope::for_subject(ORG, &second);
    replica.authority.set(&hidden, 1, 0);
    assert!(replica.read(member(), PROJECT).await);
    assert!(!replica.read(second, PROJECT).await);
    let before = replica.calls();
    assert!(replica.read(member(), PERSONAL).await);
    assert_eq!(before, replica.calls());
}

#[tokio::test]
async fn stream_replacement_and_drop_require_new_proof_and_fence_in_flight_results() {
    let replica = Replica::new();
    let gate = replica.projection.next.block();
    let old = replica.start_read(member(), ORG);
    gate.wait().await;
    let replacement = replica.invalidator.attach();
    drop(replica.stream);
    gate.release.notify_one();
    assert!(!old.await.unwrap());
    let checker = replica.checker;
    assert!(checker
        .check(member(), Permission::Read, ORG)
        .await
        .unwrap());
    drop(replacement);
    assert!(!checker
        .check(member(), Permission::Read, ORG)
        .await
        .unwrap());
    replica.authority.respond(Answer::Current(true));
    assert!(checker
        .check(member(), Permission::Read, ORG)
        .await
        .unwrap());
    replica.authority.respond(Answer::Unavailable);
    assert!(!checker
        .check(member(), Permission::Read, ORG)
        .await
        .unwrap());
    let _connected = replica.invalidator.attach();
    assert!(!checker
        .check(member(), Permission::Read, ORG)
        .await
        .unwrap());
}

#[tokio::test]
async fn stale_authority_allow_cannot_return_after_a_new_commit_or_detach_cycle() {
    let replica = Replica::new();
    let scope = PermissionScope::Resource(ORG);
    replica.authority.respond(Answer::Current(true));
    let gate = replica.authority.next.block();
    let stale = replica.start_read(member(), PROJECT);
    gate.wait().await;
    replica.stream.notify(committed(&scope, 1));
    gate.release.notify_one();
    assert!(!stale.await.unwrap());
    replica.authority.set(&scope, 1, 0);
    let gate = replica.authority.next.block();
    let stale = replica.start_read(member(), PROJECT);
    gate.wait().await;
    replica.stream.detach(scope).reconnect();
    gate.release.notify_one();
    assert!(!stale.await.unwrap());
    replica.authority.respond(Answer::Unavailable);
    assert!(!replica.read(member(), PROJECT).await);
    assert_eq!(replica.calls().0, 0);
}

#[tokio::test]
async fn missing_dependencies_and_inconsistent_subjects_cannot_reach_the_projection() {
    let replica = Replica::new();
    replica.authority.unresolved.store(true, Ordering::SeqCst);
    assert!(!replica.read(member(), COMPONENT).await);
    replica.authority.unresolved.store(false, Ordering::SeqCst);
    let mut invalid = member();
    invalid.user_id = Uuid::nil();
    assert!(!replica.read(invalid, COMPONENT).await);
    assert_eq!(replica.calls(), (0, 0));
}

#[tokio::test]
async fn zero_ttl_skips_decision_caching_but_preserves_fences_and_projection_errors() {
    let replica = Replica::with_ttl(Duration::ZERO);
    assert!(replica.read(member(), PROJECT).await);
    replica.projection.fail.store(true, Ordering::SeqCst);
    assert!(replica
        .checker
        .check(member(), Permission::Read, PROJECT)
        .await
        .is_err());
    replica.projection.fail.store(false, Ordering::SeqCst);
    let scope = PermissionScope::Resource(PROJECT);
    replica.stream.notify(committed(&scope, 1));
    replica.authority.set(&scope, 1, 0);
    assert!(!replica.read(member(), PROJECT).await);
    assert_eq!(replica.calls().0, 2);
}

#[tokio::test]
async fn notification_between_slot_lookup_and_hit_validation_revokes_the_hit() {
    let replica = Replica::new();
    let reader = Arc::new(replica.invalidator.attach());
    assert!(replica.read(member(), PROJECT).await);
    let scope = PermissionScope::Resource(PROJECT);
    replica.authority.set(&scope, 1, 0);
    *replica.authority.on_resolution.lock().unwrap() = Some((reader.clone(), committed(&scope, 1)));
    assert!(!replica.read(member(), PROJECT).await);
    assert_eq!(replica.calls().0, 1);
}

#[tokio::test]
async fn commit_after_the_projection_returns_still_prevents_publication() {
    let replica = Replica::new();
    let reader = Arc::new(replica.invalidator.attach());
    let gate = replica.projection.next.block();
    let late = replica.start_read(member(), PROJECT);
    gate.wait().await;
    let scope = PermissionScope::Resource(PROJECT);
    *replica.authority.on_resolution.lock().unwrap() = Some((reader.clone(), committed(&scope, 1)));
    gate.release.notify_one();
    assert!(!late.await.unwrap());
    replica.projection.allow.store(false, Ordering::SeqCst);
    reader.notify(projected(&scope, 1));
    assert!(!replica.read(member(), PROJECT).await);
    assert_eq!(replica.calls().0, 2);
}

#[tokio::test]
async fn demotion_preserves_proven_read_without_renewing_a_cached_write() {
    let replica = Replica::new();
    let scope = PermissionScope::for_subject(ORG, &member());
    assert!(replica
        .checker
        .check(member(), Permission::Write, PROJECT)
        .await
        .unwrap());
    assert!(replica.read(member(), PROJECT).await);
    replica.stream.notify(committed(&scope, 1));
    replica.authority.set(&scope, 1, 0);
    replica.authority.respond(Answer::ReadOnly);
    assert!(replica.read(member(), PROJECT).await);
    assert!(!replica
        .checker
        .check(member(), Permission::Write, PROJECT)
        .await
        .unwrap());
    assert_eq!(replica.calls().0, 2, "stale projection was not consulted");
}

#[tokio::test]
async fn cold_scope_and_earlier_projection_watermarks_are_not_implicitly_trusted() {
    let replica = Replica::new();
    let scope = PermissionScope::Resource(PROJECT);
    replica.stream.notify(committed(&scope, 1));
    replica.stream.notify(committed(&scope, 2));
    replica.stream.notify(projected(&scope, 1));
    replica.authority.respond(Answer::Current(true));
    replica.authority.set(&scope, 2, 0);
    assert!(!replica.read(member(), PROJECT).await);
    replica.authority.set(&scope, 2, 1);
    assert!(replica.read(member(), PROJECT).await);
    replica.stream.notify(committed(&scope, u64::MAX));
    replica.stream.notify(projected(&scope, u64::MAX));
    replica.stream.notify(committed(&scope, 1));
    assert!(!replica.read(member(), PROJECT).await);
    assert_eq!(replica.calls().0, 0);
}

#[tokio::test]
async fn unrelated_retirement_preserves_a_warm_hit_and_an_unacknowledged_floor() {
    let replica = Replica::new();
    let pending = PermissionScope::Resource(PROJECT);
    assert!(replica.read(member(), PERSONAL).await);
    assert!(replica.read(member(), PROJECT).await);
    replica.stream.notify(committed(&pending, 1));
    for id in 100..400 {
        let scope = PermissionScope::Resource(ResourceRef::new("project", Uuid::from_u128(id)));
        replica.stream.notify(committed(&scope, 1));
        replica.stream.notify(projected(&scope, 1));
    }
    let before = replica.calls();
    replica.authority.respond(Answer::Current(true));
    replica.projection.allow.store(false, Ordering::SeqCst);
    assert!(replica.read(member(), PERSONAL).await);
    assert_eq!(replica.calls(), before);
    assert!(!replica.read(member(), PROJECT).await, "writer is behind");
}

#[tokio::test]
async fn unresolved_dependencies_fail_closed_on_a_hit_and_after_a_remote_answer() {
    let replica = Replica::new();
    assert!(replica.read(member(), PROJECT).await);
    replica.authority.unresolved.store(true, Ordering::SeqCst);
    assert!(!replica.read(member(), PROJECT).await);
    replica.authority.unresolved.store(false, Ordering::SeqCst);
    let gate = replica.projection.next.block();
    let late = replica.start_read(member(), COMPONENT);
    gate.wait().await;
    replica.authority.unresolved.store(true, Ordering::SeqCst);
    gate.release.notify_one();
    assert!(!late.await.unwrap());
}

#[tokio::test]
async fn overlapping_project_and_member_removals_need_both_watermarks() {
    let replica = Replica::new();
    let project = PermissionScope::Resource(PROJECT);
    let membership = PermissionScope::for_subject(ORG, &member());
    assert!(replica.read(member(), COMPONENT).await);
    replica.stream.notify(committed(&membership, 1));
    replica.stream.notify(committed(&project, 1));
    replica.authority.set(&membership, 1, 0);
    replica.authority.set(&project, 1, 0);
    assert!(!replica.read(member(), COMPONENT).await);
    replica.stream.notify(projected(&membership, 1));
    replica.authority.set(&membership, 1, 1);
    assert!(!replica.read(member(), COMPONENT).await);
    assert_eq!(replica.calls().0, 1);
    replica.stream.notify(projected(&project, 1));
    replica.authority.respond(Answer::Unavailable);
    assert!(replica.read(member(), COMPONENT).await);
    assert_eq!(replica.calls().0, 2);
}

#[tokio::test]
async fn disconnected_startup_rechecks_every_decision_and_never_uses_the_projection() {
    let replica = Replica::new();
    let (checker, events) = CachedPermissionChecker::with_invalidation(
        replica.projection.clone(),
        Duration::from_secs(60),
        128,
        replica.authority.clone(),
    );
    assert!(!checker
        .check(member(), Permission::Read, ORG)
        .await
        .unwrap());
    replica.authority.respond(Answer::Current(true));
    assert!(checker
        .check(member(), Permission::Read, ORG)
        .await
        .unwrap());
    replica.authority.respond(Answer::Unavailable);
    assert!(!checker
        .check(member(), Permission::Read, ORG)
        .await
        .unwrap());
    let _reader = events.attach();
    assert!(!checker
        .check(member(), Permission::Read, ORG)
        .await
        .unwrap());
    assert_eq!(replica.calls(), (0, 4));
}

#[tokio::test]
async fn retired_reader_cannot_acknowledge_a_new_readers_pending_change() {
    let replica = Replica::new();
    let current = replica.invalidator.attach();
    let scope = PermissionScope::Resource(ORG);
    assert!(replica.read(member(), ORG).await);
    current.notify(committed(&scope, 1));
    replica.stream.notify(projected(&scope, 1));
    replica.authority.set(&scope, 1, 0);
    assert!(!replica.read(member(), ORG).await);
    assert_eq!(replica.calls().0, 1);
}
