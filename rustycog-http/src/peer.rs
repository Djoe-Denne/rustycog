//! Connection-bound workload admission. The public DER extension is never a credential.

use std::future::{ready, Ready};
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::http::{Extensions, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::future::Either;
use rustls::pki_types::DnsName;
use tower::{Layer, Service};
use x509_parser::certificate::X509Certificate;
use x509_parser::extensions::GeneralName;

pub(super) const GATEWAY_SAN: &str = "envoy-mesh";

#[derive(Clone, Copy, Debug)]
pub(super) struct CertificateWindow {
    pub(super) not_before: i64,
    pub(super) not_after: i64,
}

impl CertificateWindow {
    pub(super) fn from_cert(cert: &X509Certificate<'_>) -> Self {
        Self {
            not_before: cert.validity().not_before.timestamp(),
            not_after: cert.validity().not_after.timestamp(),
        }
    }

    pub(super) fn contains(self, now: i64) -> bool {
        (self.not_before..self.not_after).contains(&now)
    }

    pub(super) fn short_lived(self) -> bool {
        (1..=3600).contains(&self.not_after.saturating_sub(self.not_before))
    }
}

/// Read-only TLS 1.3 client identity. Each connection shares one `Arc` across
/// requests. Use [`PeerSanGuard`] for admission; metadata alone grants no access.
#[derive(Debug)]
pub struct PeerWorkloadIdentity {
    dns_sans: Box<[String]>,
    gateway: bool,
    expires_at: i64,
}

impl PeerWorkloadIdentity {
    /// DNS names from the verified leaf, without CN, IP or URI substitutions.
    #[must_use]
    pub fn dns_sans(&self) -> &[String] {
        &self.dns_sans
    }

    /// Exclusive certificate expiry, in seconds since the Unix epoch.
    #[must_use]
    pub const fn expires_at_unix_seconds(&self) -> i64 {
        self.expires_at
    }
}

pub(super) fn exact_dns_name(name: &str) -> bool {
    !name.ends_with('.')
        && !name.contains('_')
        && !name.contains('*')
        && DnsName::try_from(name).is_ok()
}

pub(super) fn leaf_dns_sans(cert: &X509Certificate<'_>) -> Option<Box<[String]>> {
    let san = cert.subject_alternative_name().ok()??;
    let mut names = Vec::new();
    for name in &san.value.general_names {
        if let GeneralName::DNSName(dns) = name {
            if !exact_dns_name(dns) {
                return None;
            }
            names.push((*dns).to_owned());
        }
    }
    (!names.is_empty()).then(|| names.into_boxed_slice())
}

pub(super) fn parse_certificate(der: &[u8]) -> Option<X509Certificate<'_>> {
    let (remaining, cert) = x509_parser::parse_x509_certificate(der).ok()?;
    remaining.is_empty().then_some(cert)
}

/// Private evidence, distinct from both public request extensions. Only the
/// TLS acceptor constructs this after rustls has authenticated the leaf.
#[derive(Debug)]
pub(super) struct VerifiedPeer {
    window: CertificateWindow,
    local: Option<CertificateWindow>,
    identity: Option<Arc<PeerWorkloadIdentity>>,
}

impl VerifiedPeer {
    pub(super) fn from_verified_leaf(der: &[u8], tls13: bool) -> Option<Self> {
        let cert = parse_certificate(der)?;
        let window = CertificateWindow::from_cert(&cert);
        let identity = if tls13 && window.short_lived() {
            leaf_dns_sans(&cert).map(|dns_sans| {
                let gateway = dns_sans
                    .iter()
                    .any(|dns| dns.eq_ignore_ascii_case(GATEWAY_SAN));
                Arc::new(PeerWorkloadIdentity {
                    dns_sans,
                    gateway,
                    expires_at: window.not_after,
                })
            })
        } else {
            None
        };
        Some(Self {
            window,
            local: None,
            identity,
        })
    }

    pub(super) const fn bind_workload_listener(&mut self, local: CertificateWindow) {
        self.local = Some(local);
    }

    fn current(&self, now: i64) -> bool {
        self.window.contains(now)
            && self
                .local
                .is_none_or(|local| local.contains(now) && self.identity.is_some())
    }

    pub(super) fn insert(self: &Arc<Self>, extensions: &mut Extensions) {
        extensions.insert(Arc::clone(self));
        if let Some(identity) = &self.identity {
            extensions.insert(identity.clone());
        }
    }

    pub(super) fn is_gateway(&self) -> bool {
        self.identity.as_ref().is_some_and(|id| id.gateway)
    }

    fn allowed_by(&self, allowed: &[String]) -> bool {
        let Some(identity) = &self.identity else {
            return false;
        };
        // A gateway certificate with extra DNS aliases must never confer
        // gateway authority on a service-only route.
        if identity.gateway {
            return allowed
                .iter()
                .any(|name| name.eq_ignore_ascii_case(GATEWAY_SAN));
        }
        identity.dns_sans().iter().any(|dns| {
            allowed
                .iter()
                .any(|expected| dns.eq_ignore_ascii_case(expected))
        })
    }
}

pub(super) fn admit<B>(req: &Request<B>) -> Result<Option<&VerifiedPeer>, StatusCode> {
    admit_with_clock(req, || chrono::Utc::now().timestamp())
}

fn admit_with_clock<B>(
    req: &Request<B>,
    now: impl FnOnce() -> i64,
) -> Result<Option<&VerifiedPeer>, StatusCode> {
    let peer = req.extensions().get::<Arc<VerifiedPeer>>().map(Arc::as_ref);
    if peer.is_some_and(|peer| !peer.current(now())) {
        return Err(StatusCode::FORBIDDEN);
    }
    // A public extension from another connection must never disagree with
    // the evidence used for admission, even if a layer copied it in-process.
    let view = req.extensions().get::<Arc<PeerWorkloadIdentity>>();
    match (peer.and_then(|peer| peer.identity.as_ref()), view) {
        (None, None) => {}
        (Some(bound), Some(view)) if Arc::ptr_eq(bound, view) => {}
        _ => return Err(StatusCode::FORBIDDEN),
    }
    // HeaderName normalizes ASCII case. Reserve the entire namespace, including
    // future fields, on raw routes and in both authentication modes.
    for name in req.headers().keys() {
        if name.as_str().starts_with("x-principal-") {
            if !peer.is_some_and(VerifiedPeer::is_gateway) {
                return Err(StatusCode::FORBIDDEN);
            }
            if req.headers().get_all(name).iter().nth(1).is_some() {
                return Err(StatusCode::UNAUTHORIZED);
            }
        }
    }
    Ok(peer)
}

/// An Axum route layer for exact workload DNS SANs.
///
/// Use `.route_layer(PeerSanGuard::new(&["hive"]))` on a raw method router.
/// The layer never authenticates an end user or replaces a permission check.
#[derive(Clone)]
pub struct PeerSanGuard {
    allowed: Option<Arc<[String]>>,
}

impl PeerSanGuard {
    /// Copy the policy once at route construction. Empty or malformed policies
    /// deny all callers. DNS comparisons are case-insensitive and exact. A
    /// gateway certificate requires an explicit `envoy-mesh` entry.
    #[must_use]
    pub fn new(allowed: &[&str]) -> Self {
        let names: Arc<[String]> = if allowed.iter().all(|name| exact_dns_name(name)) {
            allowed.iter().map(|name| (*name).to_owned()).collect()
        } else {
            Arc::default()
        };
        Self {
            allowed: Some(names),
        }
    }

    pub(super) const fn provenance() -> Self {
        Self { allowed: None }
    }

    fn check<B>(&self, req: &Request<B>) -> Result<(), StatusCode> {
        let peer = admit(req)?;
        let Some(allowed) = &self.allowed else {
            return Ok(());
        };
        if !peer.is_some_and(|peer| peer.allowed_by(allowed)) {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(())
    }
}

impl<S> Layer<S> for PeerSanGuard {
    type Service = PeerSanService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        PeerSanService {
            inner,
            guard: self.clone(),
        }
    }
}

#[derive(Clone)]
pub struct PeerSanService<S> {
    inner: S,
    guard: PeerSanGuard,
}

impl<S, B> Service<Request<B>> for PeerSanService<S>
where
    S: Service<Request<B>, Response = Response>,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Either<S::Future, Ready<Result<Response, S::Error>>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<B>) -> Self::Future {
        match self.guard.check(&req) {
            Ok(()) => Either::Left(self.inner.call(req)),
            Err(status) => Either::Right(ready(Ok(status.into_response()))),
        }
    }
}

#[cfg(test)]
#[path = "peer_tests.rs"]
mod tests;
