//! `PermissionChecker` implementations.
//!
//! - [`OpenFgaPermissionChecker`] is the production implementation. It calls
//!   the `OpenFGA` `Check` HTTP endpoint.
//! - [`InMemoryPermissionChecker`] is a deterministic implementation intended
//!   for unit and integration tests.
//! - [`CachedPermissionChecker`] wraps any inner checker with a short-TTL
//!   cache and optional scoped invalidation.

use std::sync::Arc;
use std::time::Duration;

use crate::rustycog_config::OpenFgaClientConfig;
use crate::rustycog_core::error::DomainError;
use async_trait::async_trait;
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use super::invalidation::{PermissionAuthority, PermissionInvalidator, ScopedCache};
use super::{Permission, PermissionChecker, RelationshipTuple, ResourceRef, Subject};

// =============================================================================
// OpenFGA
// =============================================================================

/// Production permission checker that calls the `OpenFGA` `Check` endpoint.
pub struct OpenFgaPermissionChecker {
    config: OpenFgaClientConfig,
    http: reqwest::Client,
}

impl OpenFgaPermissionChecker {
    /// Build an HTTP client for the configured `OpenFGA` endpoint.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError`] if the HTTP client cannot be constructed.
    pub fn new(config: OpenFgaClientConfig) -> Result<Self, DomainError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| DomainError::Internal {
                message: format!("Failed to build OpenFGA HTTP client: {e}"),
            })?;
        Ok(Self { config, http })
    }

    fn check_url(&self) -> String {
        format!(
            "{}/stores/{}/check",
            self.config.api_url().trim_end_matches('/'),
            self.config.store_id
        )
    }

    fn read_url(&self) -> String {
        format!(
            "{}/stores/{}/read",
            self.config.api_url().trim_end_matches('/'),
            self.config.store_id
        )
    }

    /// Read stored relationship tuples. Pass `None` to leave a field unconstrained.
    ///
    /// This is the `OpenFGA` `Read` API (persisted tuples only, not computed
    /// usersets). Pages through `continuation_token` until exhausted.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError`] if the HTTP call fails or the response cannot
    /// be decoded.
    pub async fn read_tuples(
        &self,
        user: Option<&str>,
        relation: Option<&str>,
        object: Option<&str>,
    ) -> Result<Vec<RelationshipTuple>, DomainError> {
        #[derive(Serialize)]
        struct ReadRequestBody {
            tuple_key: ReadTupleKey,
            #[serde(skip_serializing_if = "Option::is_none")]
            continuation_token: Option<String>,
        }

        #[derive(Serialize, Default)]
        struct ReadTupleKey {
            #[serde(skip_serializing_if = "Option::is_none")]
            user: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            relation: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            object: Option<String>,
        }

        #[derive(Deserialize)]
        struct ReadResponseBody {
            #[serde(default)]
            tuples: Vec<ReadTupleEntry>,
            #[serde(default)]
            continuation_token: Option<String>,
        }

        #[derive(Deserialize)]
        struct ReadTupleEntry {
            key: RelationshipTuple,
        }

        let tuple_key = ReadTupleKey {
            user: user.map(ToOwned::to_owned),
            relation: relation.map(ToOwned::to_owned),
            object: object.map(ToOwned::to_owned),
        };

        let mut collected = Vec::new();
        let mut continuation_token: Option<String> = None;
        loop {
            let body = ReadRequestBody {
                tuple_key: ReadTupleKey {
                    user: tuple_key.user.clone(),
                    relation: tuple_key.relation.clone(),
                    object: tuple_key.object.clone(),
                },
                continuation_token,
            };

            let mut req = self.http.post(self.read_url()).json(&body);
            if let Some(token) = &self.config.api_token {
                req = req.bearer_auth(token);
            }

            let response = req.send().await.map_err(|e| DomainError::Internal {
                message: format!("OpenFGA Read request failed: {e}"),
            })?;

            let status = response.status();
            if !status.is_success() {
                let text = response.text().await.unwrap_or_default();
                warn!(
                    status = %status,
                    body = %text,
                    "OpenFGA Read returned non-success status"
                );
                return Err(DomainError::Internal {
                    message: format!("OpenFGA Read returned {status}: {text}"),
                });
            }

            let decoded: ReadResponseBody =
                response.json().await.map_err(|e| DomainError::Internal {
                    message: format!("Failed to decode OpenFGA Read response: {e}"),
                })?;
            collected.extend(decoded.tuples.into_iter().map(|entry| entry.key));
            match decoded.continuation_token {
                Some(token) if !token.is_empty() => continuation_token = Some(token),
                _ => break,
            }
        }

        Ok(collected)
    }
}

#[derive(Serialize)]
struct CheckRequestBody<'a> {
    tuple_key: CheckTupleKey<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    authorization_model_id: Option<&'a str>,
}

#[derive(Serialize)]
struct CheckTupleKey<'a> {
    user: String,
    relation: &'a str,
    object: String,
}

#[derive(Deserialize)]
struct CheckResponseBody {
    #[serde(default)]
    allowed: bool,
}

#[async_trait]
impl PermissionChecker for OpenFgaPermissionChecker {
    async fn check(
        &self,
        subject: Subject,
        action: Permission,
        resource: ResourceRef,
    ) -> Result<bool, DomainError> {
        let body = CheckRequestBody {
            tuple_key: CheckTupleKey {
                user: subject.to_string(),
                relation: action.relation(),
                object: resource.as_object_string(),
            },
            authorization_model_id: self.config.authorization_model_id.as_deref(),
        };

        let mut req = self.http.post(self.check_url()).json(&body);
        if let Some(token) = &self.config.api_token {
            req = req.bearer_auth(token);
        }

        let response = req.send().await.map_err(|e| DomainError::Internal {
            message: format!("OpenFGA Check request failed: {e}"),
        })?;

        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            warn!(
                status = %status,
                body = %text,
                "OpenFGA Check returned non-success status"
            );
            return Err(DomainError::Internal {
                message: format!("OpenFGA Check returned {status}: {text}"),
            });
        }

        let decoded: CheckResponseBody =
            response.json().await.map_err(|e| DomainError::Internal {
                message: format!("Failed to decode OpenFGA Check response: {e}"),
            })?;

        debug!(
            subject = %subject,
            action = %action,
            resource = %resource,
            allowed = decoded.allowed,
            "OpenFGA Check decision"
        );
        Ok(decoded.allowed)
    }
}

// =============================================================================
// In-memory (test)
// =============================================================================

/// In-memory permission checker used by unit tests and local fixtures.
#[derive(Default)]
pub struct InMemoryPermissionChecker {
    tuples: std::sync::RwLock<std::collections::HashSet<(String, Permission, ResourceRef)>>,
}

impl InMemoryPermissionChecker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Grant `action` on `resource` to `subject`.
    pub fn allow(&self, subject: Subject, action: Permission, resource: ResourceRef) {
        let mut guard = self
            .tuples
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert((subject.to_string(), action, resource));
    }

    /// Revoke `action` on `resource` from `subject`.
    pub fn deny(&self, subject: Subject, action: Permission, resource: ResourceRef) {
        let mut guard = self
            .tuples
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&(subject.to_string(), action, resource));
    }
}

#[async_trait]
impl PermissionChecker for InMemoryPermissionChecker {
    async fn check(
        &self,
        subject: Subject,
        action: Permission,
        resource: ResourceRef,
    ) -> Result<bool, DomainError> {
        let guard = self
            .tuples
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard.contains(&(subject.to_string(), action, resource)))
    }
}

// =============================================================================
// Cache decorator
// =============================================================================

pub(super) type CacheKey = (Subject, Permission, ResourceRef);

enum DecisionCache {
    Timed(Cache<CacheKey, bool>),
    Fenced(ScopedCache),
}

/// Short-TTL cache around any [`PermissionChecker`].
///
/// Decisions are keyed by the full `(subject, action, resource)`. Anonymous
/// wildcard decisions are never cached. For live revocation, use
/// [`Self::with_invalidation`] and keep the subscription with its reader.
pub struct CachedPermissionChecker {
    inner: Arc<dyn PermissionChecker>,
    cache: DecisionCache,
}

impl CachedPermissionChecker {
    /// Time-based expiration only. A revoke can remain invisible until expiry.
    pub fn new(inner: Arc<dyn PermissionChecker>, ttl: Duration, max_capacity: u64) -> Self {
        let cache = Cache::builder()
            .time_to_live(ttl)
            .max_capacity(max_capacity)
            .build();
        Self {
            inner,
            cache: DecisionCache::Timed(cache),
        }
    }

    /// Create a checker and its notification handle. Starts disconnected.
    ///
    /// A zero TTL or capacity disables decision storage, preserving the
    /// revocation checks. See [`super::invalidation`] for the consumer contract.
    #[must_use]
    pub fn with_invalidation(
        inner: Arc<dyn PermissionChecker>,
        ttl: Duration,
        max_capacity: u64,
        authority: Arc<dyn PermissionAuthority>,
    ) -> (Self, PermissionInvalidator) {
        let (cache, invalidator) = ScopedCache::new(ttl, max_capacity, authority);
        let checker = Self {
            inner,
            cache: DecisionCache::Fenced(cache),
        };
        (checker, invalidator)
    }
}

#[async_trait]
impl PermissionChecker for CachedPermissionChecker {
    async fn check(
        &self,
        subject: Subject,
        action: Permission,
        resource: ResourceRef,
    ) -> Result<bool, DomainError> {
        let cache = match &self.cache {
            DecisionCache::Fenced(cache) => {
                return cache
                    .check(self.inner.as_ref(), subject, action, resource)
                    .await;
            }
            DecisionCache::Timed(cache) => cache,
        };

        // Preserve immediate public->private visibility for anonymous reads;
        // authenticated cache keys below retain both subject kind and authority.
        if subject.is_wildcard() {
            return self.inner.check(subject, action, resource).await;
        }

        let key = (subject.clone(), action, resource);
        if let Some(hit) = cache.get(&key).await {
            return Ok(hit);
        }

        let decision = self.inner.check(subject, action, resource).await?;
        cache.insert(key, decision).await;
        Ok(decision)
    }
}

// =============================================================================
// Metrics decorator
// =============================================================================

/// Instrumented `PermissionChecker` that emits a `tracing` span and a
/// structured event per decision.
///
/// Point a `tracing` subscriber / `OpenTelemetry` bridge at these events to
/// capture p50/p95/p99 latency, allow vs deny rate, and error counts. When
/// no subscriber is wired the overhead is a single `Instant::now()` pair.
pub struct MetricsPermissionChecker {
    inner: Arc<dyn PermissionChecker>,
}

impl MetricsPermissionChecker {
    pub fn new(inner: Arc<dyn PermissionChecker>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl PermissionChecker for MetricsPermissionChecker {
    async fn check(
        &self,
        subject: Subject,
        action: Permission,
        resource: ResourceRef,
    ) -> Result<bool, DomainError> {
        let started = std::time::Instant::now();
        let result = self.inner.check(subject.clone(), action, resource).await;
        let elapsed_us = started.elapsed().as_micros();

        match &result {
            Ok(allowed) => tracing::info!(
                target: "permission_checker",
                subject = %subject,
                action = %action,
                resource = %resource,
                decision = if *allowed { "allow" } else { "deny" },
                elapsed_us = %elapsed_us,
                "permission decision"
            ),
            Err(error) => tracing::warn!(
                target: "permission_checker",
                subject = %subject,
                action = %action,
                resource = %resource,
                error = %error,
                elapsed_us = %elapsed_us,
                "permission decision error"
            ),
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn principal_cache_keys_include_issuer() {
        use crate::rustycog_permission::{PrincipalPolicy, PrincipalRef};
        let policy = PrincipalPolicy::new("https://platform.example/iam", false).unwrap();
        let id = uuid::Uuid::new_v4();
        let platform = Subject::from_principal(
            PrincipalRef::new(&policy.platform_issuer, id).unwrap(),
            &policy,
        )
        .unwrap();
        let org1 = Subject::from_principal(
            PrincipalRef::new("https://org1.example/iam", id).unwrap(),
            &policy,
        )
        .unwrap();
        let org2 = Subject::from_principal(
            PrincipalRef::new("https://org2.example/iam", id).unwrap(),
            &policy,
        )
        .unwrap();
        let inner = Arc::new(InMemoryPermissionChecker::new());
        let resource = ResourceRef::new("organization", uuid::Uuid::new_v4());
        inner.allow(Subject::new(id), Permission::Admin, resource);
        let cached = CachedPermissionChecker::new(inner.clone(), Duration::from_secs(30), 128);
        assert!(cached
            .check(platform.clone(), Permission::Admin, resource)
            .await
            .unwrap());
        assert!(!cached
            .check(org1.clone(), Permission::Admin, resource)
            .await
            .unwrap());
        assert!(!cached
            .check(org2.clone(), Permission::Admin, resource)
            .await
            .unwrap());
        // Own qualified grant is effective without leaking into another authority.
        inner.allow(org1.clone(), Permission::Write, resource);
        assert!(cached
            .check(org1, Permission::Write, resource)
            .await
            .unwrap());
        assert!(!cached
            .check(org2, Permission::Write, resource)
            .await
            .unwrap());
        assert!(!cached
            .check(platform, Permission::Write, resource)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn in_memory_checker_allows_after_grant() {
        let checker = InMemoryPermissionChecker::new();
        let subject = Subject::new(uuid::Uuid::new_v4());
        let resource = ResourceRef::new("organization", uuid::Uuid::new_v4());

        assert!(!checker
            .check(subject.clone(), Permission::Read, resource)
            .await
            .unwrap());

        checker.allow(subject.clone(), Permission::Read, resource);
        assert!(checker
            .check(subject.clone(), Permission::Read, resource)
            .await
            .unwrap());

        checker.deny(subject.clone(), Permission::Read, resource);
        assert!(!checker
            .check(subject, Permission::Read, resource)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn cached_checker_serves_second_call_from_cache() {
        let inner = Arc::new(InMemoryPermissionChecker::new());
        let subject = Subject::new(uuid::Uuid::new_v4());
        let resource = ResourceRef::new("project", uuid::Uuid::new_v4());
        inner.allow(subject.clone(), Permission::Write, resource);

        let cached = CachedPermissionChecker::new(
            inner.clone() as Arc<dyn PermissionChecker>,
            Duration::from_secs(30),
            128,
        );

        assert!(cached
            .check(subject.clone(), Permission::Write, resource)
            .await
            .unwrap());
        inner.deny(subject.clone(), Permission::Write, resource);
        assert!(cached
            .check(subject, Permission::Write, resource)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn cached_checker_bypasses_cache_for_wildcard_subject() {
        let inner = Arc::new(InMemoryPermissionChecker::new());
        let wildcard = Subject::wildcard();
        let resource = ResourceRef::new("project", uuid::Uuid::new_v4());
        inner.allow(wildcard.clone(), Permission::Read, resource);

        let cached = CachedPermissionChecker::new(
            inner.clone() as Arc<dyn PermissionChecker>,
            Duration::from_secs(30),
            128,
        );

        // First wildcard check -> allow (inner has the tuple).
        assert!(cached
            .check(wildcard.clone(), Permission::Read, resource)
            .await
            .unwrap());

        // Flip the inner decision. With the cache bypassed, the next
        // wildcard call must observe the new state immediately. If the
        // wildcard were cached, this assertion would fail because the
        // cached `true` would be returned instead.
        inner.deny(wildcard.clone(), Permission::Read, resource);
        assert!(!cached
            .check(wildcard, Permission::Read, resource)
            .await
            .unwrap());

        // Sanity: a concrete user-id subject with the same key shape is
        // still cached (regression guard for the rest of the cache logic).
        let user_subject = Subject::new(uuid::Uuid::new_v4());
        inner.allow(user_subject.clone(), Permission::Read, resource);
        assert!(cached
            .check(user_subject.clone(), Permission::Read, resource)
            .await
            .unwrap());
        inner.deny(user_subject.clone(), Permission::Read, resource);
        assert!(cached
            .check(user_subject, Permission::Read, resource)
            .await
            .unwrap()); // cached
    }
}
