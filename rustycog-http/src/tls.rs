//! Optional TLS client authentication for the HTTP listener.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use anyhow::Context as _;
use axum::http::Request;
use axum_server::accept::Accept;
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::RootCertStore;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::server::TlsStream;
use tower::Service;

use crate::rustycog_config::ServerConfig;

use super::peer::{CertificateWindow, PeerWorkloadIdentity, VerifiedPeer};

/// Leaf TLS client certificate presented during the handshake, as raw DER.
///
/// The legacy listeners insert this extension when a certificate was accepted.
/// The opt-in workload listener shares [`PeerWorkloadIdentity`] instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerClientCertificate {
    /// DER-encoded end-entity (leaf) certificate bytes.
    pub der: Vec<u8>,
}

pub fn install_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// Build a rustls server config that verifies client certs against
/// `tls_client_ca_path`.
///
/// `tls_require_client_cert` false still accepts connections without a
/// certificate. True requires one. Callers must refuse to start when the
/// flag is true and the CA path is empty.
///
/// # Errors
///
/// Returns an error if the crypto provider cannot be used, the server
/// certificate/key or client CA PEM cannot be loaded, or rustls rejects the
/// resulting configuration.
pub fn rustls_config_with_client_auth(config: &ServerConfig) -> anyhow::Result<RustlsConfig> {
    install_crypto_provider();

    let certs = load_certs(&config.tls_cert_path)?;
    let key = load_private_key(&config.tls_key_path)?;
    let roots = load_client_ca_roots(&config.tls_client_ca_path)?;
    mtls_config(
        certs,
        key,
        Arc::new(roots),
        config.tls_require_client_cert,
        rustls::DEFAULT_VERSIONS,
    )
}

pub(super) fn mtls_config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    roots: Arc<RootCertStore>,
    required: bool,
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> anyhow::Result<RustlsConfig> {
    let mut verifier_builder = WebPkiClientVerifier::builder(roots);
    if !required {
        verifier_builder = verifier_builder.allow_unauthenticated();
    }
    let verifier = verifier_builder
        .build()
        .context("failed to build TLS client certificate verifier")?;

    let mut server_config = rustls::ServerConfig::builder_with_protocol_versions(versions)
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, key)
        .context("invalid TLS server certificate or private key")?;
    server_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    Ok(RustlsConfig::from_config(Arc::new(server_config)))
}

pub(super) fn load_certs(path: &str) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let certs = CertificateDer::pem_file_iter(path)
        .with_context(|| format!("failed to read TLS certificate {path}"))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("invalid TLS certificate PEM in {path}"))?;
    if certs.is_empty() {
        anyhow::bail!("no certificates in {path}");
    }
    Ok(certs)
}

pub(super) fn load_private_key(path: &str) -> anyhow::Result<PrivateKeyDer<'static>> {
    PrivateKeyDer::from_pem_file(path)
        .with_context(|| format!("failed to read TLS private key {path}"))
}

fn load_client_ca_roots(path: &str) -> anyhow::Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    let certs = CertificateDer::pem_file_iter(path)
        .with_context(|| format!("failed to read TLS client CA {path}"))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("invalid TLS client CA PEM in {path}"))?;
    if certs.is_empty() {
        anyhow::bail!("no certificates in TLS client CA {path}");
    }
    for cert in certs {
        roots
            .add(cert)
            .with_context(|| format!("invalid TLS client CA certificate in {path}"))?;
    }
    Ok(roots)
}

/// Attach evidence from the verified TLS session to the connection's service.
#[derive(Clone)]
pub struct PeerClientCertAcceptor {
    inner: RustlsAcceptor,
    workload: Option<CertificateWindow>,
}

impl PeerClientCertAcceptor {
    pub fn new(config: RustlsConfig) -> Self {
        Self {
            inner: RustlsAcceptor::new(config),
            workload: None,
        }
    }

    pub(super) fn workload(config: RustlsConfig, window: CertificateWindow) -> Self {
        Self {
            inner: RustlsAcceptor::new(config),
            workload: Some(window),
        }
    }
}

impl<I, S> Accept<I, S> for PeerClientCertAcceptor
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: Send + 'static,
{
    type Stream = TlsStream<I>;
    type Service = InjectPeerClientCertService<S>;
    type Future = Pin<Box<dyn Future<Output = io::Result<(Self::Stream, Self::Service)>> + Send>>;

    fn accept(&self, stream: I, service: S) -> Self::Future {
        let inner = self.inner.clone();
        let workload = self.workload;
        Box::pin(async move {
            if workload.is_some_and(|window| !window.contains(chrono::Utc::now().timestamp())) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "workload listener certificate is outside its validity window",
                ));
            }
            let (tls_stream, service) = inner.accept(stream, service).await?;
            let peer = peer_from_tls_stream(&tls_stream, workload)?;
            Ok((
                tls_stream,
                InjectPeerClientCertService {
                    inner: service,
                    peer,
                },
            ))
        })
    }
}

#[derive(Clone)]
struct ConnectionPeer {
    certificate: Option<Arc<PeerClientCertificate>>,
    evidence: Arc<VerifiedPeer>,
}

fn peer_from_tls_stream<I>(
    tls_stream: &TlsStream<I>,
    workload: Option<CertificateWindow>,
) -> io::Result<Option<ConnectionPeer>> {
    let connection = tls_stream.get_ref().1;
    let Some(leaf) = connection
        .peer_certificates()
        .and_then(|certs| certs.first())
    else {
        if workload.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "missing workload client certificate",
            ));
        }
        return Ok(None);
    };
    let tls13 = connection.protocol_version() == Some(rustls::ProtocolVersion::TLSv1_3);
    let mut evidence = VerifiedPeer::from_verified_leaf(leaf, tls13)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid TLS peer leaf"))?;
    if let Some(local) = workload {
        evidence.bind_workload_listener(local);
    }
    Ok(Some(ConnectionPeer {
        certificate: workload
            .is_none()
            .then(|| Arc::new(PeerClientCertificate { der: leaf.to_vec() })),
        evidence: Arc::new(evidence),
    }))
}

/// Clones of the service share all of the connection's immutable evidence.
#[derive(Clone)]
pub struct InjectPeerClientCertService<S> {
    inner: S,
    peer: Option<ConnectionPeer>,
}

impl<S, B> Service<Request<B>> for InjectPeerClientCertService<S>
where
    S: Service<Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<B>) -> Self::Future {
        // Only the accepted handshake supplies this extension. Preserve the
        // SocketAddr make-service's ConnectInfo layer; never derive a peer here.
        let extensions = req.extensions_mut();
        extensions.remove::<Arc<VerifiedPeer>>();
        extensions.remove::<Arc<PeerWorkloadIdentity>>();
        extensions.remove::<PeerClientCertificate>();
        if let Some(peer) = &self.peer {
            peer.evidence.insert(extensions);
            // Legacy consumers require an owned Vec. Admission never reads it.
            if let Some(certificate) = &peer.certificate {
                extensions.insert(certificate.as_ref().clone());
            }
        }
        self.inner.call(req)
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::extract::ConnectInfo;
    use axum::routing::get;
    use axum::{Extension, Router};
    use std::net::SocketAddr;

    async fn observe(
        ConnectInfo(addr): ConnectInfo<SocketAddr>,
        peer: Option<Extension<PeerClientCertificate>>,
        evidence: Option<Extension<Arc<VerifiedPeer>>>,
        identity: Option<Extension<Arc<PeerWorkloadIdentity>>>,
    ) -> String {
        assert_eq!(peer.is_some(), evidence.is_some());
        assert_eq!(peer.is_some(), identity.is_some());
        if let Some(Extension(identity)) = identity {
            assert_eq!(identity.dns_sans(), &["fixture"]);
        }
        let cert = peer.map(|Extension(peer)| peer.der);
        format!("{addr}:{}", cert == Some(vec![1, 2, 3]))
    }

    fn signed_fixture(name: &str) -> Arc<VerifiedPeer> {
        let mut params = rcgen::CertificateParams::new(vec![name.to_owned()]).unwrap();
        params.not_before = x509_parser::time::ASN1Time::now().to_datetime();
        params.not_after = params.not_before + std::time::Duration::from_secs(600);
        let cert = params
            .self_signed(&rcgen::KeyPair::generate().unwrap())
            .unwrap();
        Arc::new(VerifiedPeer::from_verified_leaf(cert.der(), true).unwrap())
    }

    async fn metadata_response(present: bool) -> String {
        // In-memory make-service target, not a listener or TLS handshake.
        let addr: SocketAddr = "192.0.2.10:4321".parse().unwrap();
        let app = Router::new().route("/", get(observe));
        let mut make = app.into_make_service_with_connect_info::<SocketAddr>();
        let service = Service::<SocketAddr>::call(&mut make, addr).await.unwrap();
        let peer = present.then(|| ConnectionPeer {
            certificate: Some(Arc::new(PeerClientCertificate { der: vec![1, 2, 3] })),
            evidence: signed_fixture("fixture"),
        });
        let mut service = InjectPeerClientCertService {
            inner: service,
            peer,
        };
        let mut req = Request::builder()
            .uri("/")
            .header("x-forwarded-for", "203.0.113.99")
            .header("x-forwarded-client-cert", "unverified-client-certificate")
            .header("x-principal-iss", "https://unverified.example")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(PeerClientCertificate { der: vec![9, 9, 9] });
        signed_fixture("unrelated").insert(req.extensions_mut());
        req.extensions_mut().insert(ConnectInfo(
            "203.0.113.99:9999".parse::<SocketAddr>().unwrap(),
        ));
        let response = service.call(req).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn socket_connect_info_survives_certificate_injection() {
        assert_eq!(metadata_response(true).await, "192.0.2.10:4321:true");
    }

    #[tokio::test]
    async fn absent_handshake_certificate_never_trusts_request_headers_or_extension() {
        assert_eq!(metadata_response(false).await, "192.0.2.10:4321:false");
    }
}
