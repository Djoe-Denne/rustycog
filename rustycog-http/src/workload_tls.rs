//! Opt-in, caller-driven rotation for owned workload listeners.

use std::sync::Arc;

use anyhow::{ensure, Context};
use axum::Router;
use axum_server::tls_rustls::RustlsConfig;
use rustls::client::{danger::ServerCertVerifier, WebPkiServerVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::RootCertStore;
use tokio::sync::watch;

use super::owned_server::{start_prepared_owned, OwnedHttpServer};
use super::peer::{exact_dns_name, leaf_dns_sans, parse_certificate, CertificateWindow};
use super::tls::{
    install_crypto_provider, load_certs, load_private_key, mtls_config, PeerClientCertAcceptor,
};
use crate::rustycog_config::ServerConfig;

/// One complete snapshot. The cert, key, verifier, session state and validity
/// window must always come from the same generation.
pub(super) struct Generation {
    tls: RustlsConfig,
    window: CertificateWindow,
}

pub(super) enum ListenerTls {
    Fixed(RustlsConfig),
    Workload(watch::Receiver<Generation>),
}

impl ListenerTls {
    pub(super) fn snapshot(&self) -> PeerClientCertAcceptor {
        match self {
            Self::Fixed(config) => PeerClientCertAcceptor::new(config.clone()),
            Self::Workload(receiver) => {
                let current = receiver.borrow();
                PeerClientCertAcceptor::workload(current.tls.clone(), current.window)
            }
        }
    }
}

/// Single writer for an owned mTLS listener.
///
/// The caller supplies rotated files at half-life and invokes
/// [`Self::reload`]. Dropping this handle leaves the
/// last generation installed until expiry; there is no detached watcher.
pub struct WorkloadTlsReload {
    config: ServerConfig,
    server_dns_san: String,
    server_ca_path: String,
    active: watch::Sender<Generation>,
}

impl WorkloadTlsReload {
    /// Call after the trusted source has staged a complete set at the original
    /// paths. File reads and validation are synchronous. Publication is atomic.
    /// Existing connections retain their original identities and expiry boundaries.
    ///
    /// # Errors
    ///
    /// Reports a stopped listener or a failed read or validation. On error
    /// the current generation is untouched.
    pub fn reload(&mut self) -> anyhow::Result<()> {
        let next = load_generation(&self.config, &self.server_dns_san, &self.server_ca_path)?;
        self.active
            .send(next)
            .map_err(|_| anyhow::anyhow!("workload listener has stopped"))
    }

    /// Schedule renewal halfway through the issued lifetime, rounded down.
    #[must_use]
    pub fn renew_at_unix_seconds(&self) -> i64 {
        let window = self.active.borrow().window;
        window.not_before + (window.not_after - window.not_before) / 2
    }

    /// Exclusive expiry of the current server leaf, in Unix seconds.
    #[must_use]
    pub fn expires_at_unix_seconds(&self) -> i64 {
        self.active.borrow().window.not_after
    }

    /// Remaining seconds for the caller's `workload_cert_expiry_seconds` gauge.
    #[must_use]
    pub fn workload_cert_expiry_seconds(&self) -> i64 {
        (self.expires_at_unix_seconds() - chrono::Utc::now().timestamp()).max(0)
    }
}

/// Start a workload listener with mandatory TLS 1.3 client authentication.
///
/// The listener avoids a per-request DER copy. Clients must present
/// short-lived DNS identities. Bind callers to routes with [`super::PeerSanGuard`].
///
/// `server_dns_san` is the expected local service name. `server_ca_path` is
/// the trusted PEM bundle for checking the local chain. Pass the configured
/// client CA path explicitly only when both roles share the same trust roots.
/// The caller owns renewal, the trusted file source and expiry reporting.
///
/// # Errors
///
/// Rejects plaintext, dual bind, optional authentication, invalid credentials
/// and bind failures. Validation precedes admission.
pub async fn start_workload_router_owned(
    app: Router,
    config: ServerConfig,
    server_dns_san: &str,
    server_ca_path: &str,
) -> anyhow::Result<(OwnedHttpServer, WorkloadTlsReload)> {
    ensure!(
        config.tls_enabled
            && config.tls_require_client_cert
            && !config.tls_client_ca_path.is_empty()
            && (config.port == 0 || config.port == config.tls_port),
        "workload listener requires TLS-only binding and mandatory client certificates"
    );
    ensure!(exact_dns_name(server_dns_san), "invalid workload DNS SAN");
    install_crypto_provider();
    let generation = load_generation(&config, server_dns_san, server_ca_path)?;
    let (active, receiver) = watch::channel(generation);
    let server = start_prepared_owned(app, &config, Some(ListenerTls::Workload(receiver))).await?;
    let reload = WorkloadTlsReload {
        config,
        server_dns_san: server_dns_san.to_owned(),
        server_ca_path: server_ca_path.to_owned(),
        active,
    };
    Ok((server, reload))
}

fn load_generation(
    config: &ServerConfig,
    expected: &str,
    server_ca_path: &str,
) -> anyhow::Result<Generation> {
    let certs = load_certs(&config.tls_cert_path)?;
    let key = load_private_key(&config.tls_key_path)?;
    let client_roots = load_roots(&config.tls_client_ca_path)?;
    let server_roots = if server_ca_path == config.tls_client_ca_path {
        client_roots.clone()
    } else {
        load_roots(server_ca_path)?
    };

    let window = validate_server_chain(&certs, expected, server_roots)?;
    let tls = mtls_config(certs, key, client_roots, true, &[&rustls::version::TLS13])?;
    // Check the exclusive boundary after chain validation and key loading.
    ensure!(
        window.contains(chrono::Utc::now().timestamp()),
        "workload server leaf is outside its validity window"
    );
    Ok(Generation { tls, window })
}

fn validate_server_chain(
    certs: &[CertificateDer<'_>],
    expected: &str,
    roots: Arc<RootCertStore>,
) -> anyhow::Result<CertificateWindow> {
    let (leaf, intermediates) = certs.split_first().context("missing workload leaf")?;
    let cert = parse_certificate(leaf).context("invalid workload leaf")?;
    let window = CertificateWindow::from_cert(&cert);
    ensure!(
        window.short_lived(),
        "workload server leaf must have a lifetime of at most one hour"
    );
    let names = leaf_dns_sans(&cert).context("missing exact workload server DNS SAN")?;
    ensure!(
        names.iter().any(|name| name.eq_ignore_ascii_case(expected)),
        "wrong workload server DNS SAN"
    );
    WebPkiServerVerifier::builder(roots)
        .build()?
        .verify_server_cert(
            leaf,
            intermediates,
            &ServerName::try_from(expected)?,
            &[],
            UnixTime::now(),
        )
        .context("invalid workload server chain")?;
    Ok(window)
}

fn load_roots(path: &str) -> anyhow::Result<Arc<RootCertStore>> {
    let mut store = RootCertStore::empty();
    for der in load_certs(path)? {
        let ca = parse_certificate(&der).context("invalid workload trust anchor")?;
        ensure!(
            ca.is_ca()
                && ca
                    .key_usage()?
                    .is_none_or(|usage| usage.value.key_cert_sign())
                && CertificateWindow::from_cert(&ca).contains(chrono::Utc::now().timestamp()),
            "workload trust anchor must be a current signing CA"
        );
        store.add(der).context("invalid workload trust anchor")?;
    }
    Ok(Arc::new(store))
}
