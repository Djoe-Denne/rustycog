use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::routing::get;
use axum::{middleware, Extension, Router};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose,
};
use reqwest::StatusCode;
use rustycog_framework::config::{AuthConfig, JwtAuthConfig, MeshAuthConfig, ServerConfig};
use rustycog_framework::http::{
    auth_middleware, optional_auth_middleware, serve_router, JwtPrincipal, OptionalAuthUser,
    SessionLivenessChecker, SessionLivenessError, SessionLivenessOutcome, SessionLivenessQuery,
    UserIdExtractor,
};
use uuid::Uuid;

const GATEWAY_SAN: &str = "envoy-mesh";
const ISSUER: &str = "https://idp.example/iam";

struct Pki {
    _dir: tempfile::TempDir,
    trust: reqwest::Certificate,
    server_cert_path: String,
    server_key_path: String,
    client_ca_path: String,
    gateway_identity: Vec<u8>,
    other_identity: Vec<u8>,
}

fn install_crypto() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

fn new_ca() -> (Certificate, KeyPair) {
    let mut params = CertificateParams::new(Vec::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, "rustycog-mesh-test-ca");
    params.key_usages.push(KeyUsagePurpose::KeyCertSign);
    params.key_usages.push(KeyUsagePurpose::DigitalSignature);
    let key = KeyPair::generate().unwrap();
    (params.self_signed(&key).unwrap(), key)
}

fn new_leaf(
    san: &str,
    eku: ExtendedKeyUsagePurpose,
    ca: &Certificate,
    ca_key: &KeyPair,
) -> (Certificate, KeyPair) {
    let mut params = CertificateParams::new(vec![san.to_string()]).unwrap();
    params.not_before = x509_parser::time::ASN1Time::now().to_datetime() - Duration::from_secs(30);
    params.not_after = params.not_before + Duration::from_secs(3600);
    params.distinguished_name.push(DnType::CommonName, san);
    params.key_usages.push(KeyUsagePurpose::DigitalSignature);
    params.extended_key_usages.push(eku);
    let key = KeyPair::generate().unwrap();
    (params.signed_by(&key, ca, ca_key).unwrap(), key)
}

fn write_pem(path: &Path, contents: &str) -> String {
    std::fs::write(path, contents).unwrap();
    path.to_string_lossy().into_owned()
}

fn generate_pki() -> Pki {
    let dir = tempfile::tempdir().unwrap();
    let (ca, ca_key) = new_ca();
    let (server, server_key) = new_leaf(
        "127.0.0.1",
        ExtendedKeyUsagePurpose::ServerAuth,
        &ca,
        &ca_key,
    );
    let (gateway, gateway_key) = new_leaf(
        GATEWAY_SAN,
        ExtendedKeyUsagePurpose::ClientAuth,
        &ca,
        &ca_key,
    );
    let (other, other_key) = new_leaf(
        "mesh-client",
        ExtendedKeyUsagePurpose::ClientAuth,
        &ca,
        &ca_key,
    );
    Pki {
        trust: reqwest::Certificate::from_der(ca.der()).unwrap(),
        server_cert_path: write_pem(&dir.path().join("server.crt"), &server.pem()),
        server_key_path: write_pem(&dir.path().join("server.key"), &server_key.serialize_pem()),
        client_ca_path: write_pem(&dir.path().join("ca.crt"), &ca.pem()),
        gateway_identity: format!("{}{}", gateway.pem(), gateway_key.serialize_pem()).into_bytes(),
        other_identity: format!("{}{}", other.pem(), other_key.serialize_pem()).into_bytes(),
        _dir: dir,
    }
}

fn listener_ports() -> (u16, u16) {
    // Keep both reservations alive so dual bind cannot collapse to TLS-only.
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let https = TcpListener::bind("127.0.0.1:0").unwrap();
    (
        http.local_addr().unwrap().port(),
        https.local_addr().unwrap().port(),
    )
}

struct NeverCalledChecker;

#[async_trait::async_trait]
impl SessionLivenessChecker for NeverCalledChecker {
    async fn check(
        &self,
        _query: &SessionLivenessQuery,
    ) -> Result<SessionLivenessOutcome, SessionLivenessError> {
        panic!("mesh admission must trust the gateway decision without a direct liveness call");
    }
}

fn extractor(gateway_san: &str) -> Arc<UserIdExtractor> {
    let auth = AuthConfig {
        jwt: JwtAuthConfig {
            platform_issuer: Some(ISSUER.into()),
            allow_historical_platform_issuer: Some(false),
            audience: Some("aiforall".into()),
            jwks_url: Some("http://127.0.0.1:9/iam/.well-known/jwks.json".into()),
            ..JwtAuthConfig::default()
        },
        mesh: MeshAuthConfig {
            trusted_gateway_san: gateway_san.into(),
        },
        ..AuthConfig::default()
    };
    Arc::new(
        UserIdExtractor::new(auth)
            .unwrap()
            .with_session_liveness_checker(Arc::new(NeverCalledChecker)),
    )
}

async fn me(Extension(principal): Extension<JwtPrincipal>) -> String {
    format!("{}|{}", principal.iss, principal.sub)
}

async fn maybe(user: OptionalAuthUser) -> String {
    user.user_id()
        .map_or_else(|| "anonymous".to_string(), |id| id.to_string())
}

struct Server {
    handle: tokio::task::JoinHandle<anyhow::Result<()>>,
    http: String,
    https: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn(pki: &Pki, gateway_san: &str) -> Server {
    let extractor = extractor(gateway_san);
    let app = Router::new()
        .route("/public", get(|| async { "public" }))
        .route(
            "/me",
            get(me).route_layer(middleware::from_fn_with_state(
                extractor.clone(),
                auth_middleware,
            )),
        )
        .route(
            "/maybe",
            get(maybe).route_layer(middleware::from_fn_with_state(
                extractor,
                optional_auth_middleware,
            )),
        );
    let (http_port, tls_port) = listener_ports();
    let config = ServerConfig {
        host: "127.0.0.1".into(),
        port: http_port,
        tls_enabled: true,
        tls_cert_path: pki.server_cert_path.clone(),
        tls_key_path: pki.server_key_path.clone(),
        tls_client_ca_path: pki.client_ca_path.clone(),
        tls_require_client_cert: false,
        tls_port,
    };
    let handle = tokio::spawn(async move { serve_router(app, config).await });
    let server = Server {
        handle,
        http: format!("http://127.0.0.1:{http_port}"),
        https: format!("https://127.0.0.1:{tls_port}"),
    };
    let probe = client(pki, None);
    wait_ready(&server, &probe, &format!("{}/maybe", server.https)).await;
    wait_ready(&server, &probe, &format!("{}/maybe", server.http)).await;
    server
}

async fn wait_ready(server: &Server, client: &reqwest::Client, url: &str) {
    let start = Instant::now();
    loop {
        assert!(!server.handle.is_finished(), "server exited before ready");
        if client.get(url).send().await.is_ok() {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "server not ready: {url}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn client(pki: &Pki, identity: Option<&[u8]>) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .use_rustls_tls()
        .tls_built_in_root_certs(false)
        .add_root_certificate(pki.trust.clone())
        .no_proxy()
        .timeout(Duration::from_secs(5));
    if let Some(pem) = identity {
        builder = builder.identity(reqwest::Identity::from_pem(pem).unwrap());
    }
    builder.build().unwrap()
}

async fn get_with_principal(client: &reqwest::Client, url: &str, sub: Uuid) -> reqwest::Response {
    client
        .get(url)
        .header("x-principal-iss", ISSUER)
        .header("x-principal-sub", sub.to_string())
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn gateway_peer_principal_is_trusted() {
    install_crypto();
    let pki = generate_pki();
    let server = spawn(&pki, GATEWAY_SAN).await;
    let gateway = client(&pki, Some(&pki.gateway_identity));
    let sub = Uuid::new_v4();

    let response = get_with_principal(&gateway, &format!("{}/me", server.https), sub).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), format!("{ISSUER}|{sub}"));

    let response = get_with_principal(&gateway, &format!("{}/maybe", server.https), sub).await;
    assert_eq!(response.text().await.unwrap(), sub.to_string());

    let anonymous = gateway
        .get(format!("{}/maybe", server.https))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::OK);
    assert_eq!(anonymous.text().await.unwrap(), "anonymous");
}

#[tokio::test]
async fn bearer_jwt_is_not_verified_in_mesh_mode() {
    install_crypto();
    let pki = generate_pki();
    let server = spawn(&pki, GATEWAY_SAN).await;
    let gateway = client(&pki, Some(&pki.gateway_identity));

    let response = gateway
        .get(format!("{}/me", server.https))
        .bearer_auth("header.payload.signature")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn other_peers_cannot_inject_a_principal() {
    install_crypto();
    let pki = generate_pki();
    let server = spawn(&pki, GATEWAY_SAN).await;
    let sub = Uuid::new_v4();
    let me = format!("{}/me", server.https);

    let other = client(&pki, Some(&pki.other_identity));
    assert_eq!(
        get_with_principal(&other, &me, sub).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_with_principal(&other, &format!("{}/maybe", server.https), sub)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    let no_cert = client(&pki, None);
    assert_eq!(
        get_with_principal(&no_cert, &me, sub).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        no_cert.get(&me).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    let plain = client(&pki, None);
    assert_eq!(
        get_with_principal(&plain, &format!("{}/me", server.http), sub)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_with_principal(&plain, &format!("{}/maybe", server.http), sub)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn standalone_authentication_requires_connection_evidence_even_with_matching_public_der() {
    use axum::{body::Body, http::Request};
    use rustycog_framework::http::PeerClientCertificate;
    use tower::Service;

    install_crypto();
    let (ca, key) = new_ca();
    let (cert, _) = new_leaf(GATEWAY_SAN, ExtendedKeyUsagePurpose::ClientAuth, &ca, &key);
    // No listener or TLS handshake has attested this request.
    let mut app = Router::new().route(
        "/me",
        get(me).route_layer(middleware::from_fn_with_state(
            extractor(GATEWAY_SAN),
            auth_middleware,
        )),
    );
    let mut request = Request::builder()
        .uri("/me")
        .header("x-principal-iss", ISSUER)
        .header("x-principal-sub", Uuid::new_v4().to_string())
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(PeerClientCertificate {
        der: cert.der().to_vec(),
    });
    let response = app.call(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn principal_namespace_is_reserved_on_raw_routes_even_with_mesh_auth_off() {
    install_crypto();
    let pki = generate_pki();
    let server = spawn(&pki, "").await;
    let other = client(&pki, Some(&pki.other_identity));
    for origin in [&server.https, &server.http] {
        let url = format!("{origin}/public");
        assert_eq!(
            other.get(&url).send().await.unwrap().status(),
            StatusCode::OK
        );
        for header in ["x-principal-iss", "x-principal-sub", "X-Principal-Extra"] {
            let response = other
                .get(&url)
                .header(header, "one")
                .header(header, "two")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{header}");
        }
    }
}

#[tokio::test]
async fn gateway_configuration_cannot_grant_another_peer_header_authority() {
    install_crypto();
    let pki = generate_pki();
    let server = spawn(&pki, "mesh-client").await;
    for identity in [&pki.other_identity, &pki.gateway_identity] {
        let peer = client(&pki, Some(identity));
        let response =
            get_with_principal(&peer, &format!("{}/me", server.https), Uuid::new_v4()).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn gateway_duplicate_headers_cannot_authenticate_or_become_anonymous() {
    install_crypto();
    let pki = generate_pki();
    let server = spawn(&pki, GATEWAY_SAN).await;
    let gateway = client(&pki, Some(&pki.gateway_identity));
    for path in ["me", "maybe"] {
        for name in ["x-principal-iss", "x-principal-sub"] {
            let response = gateway
                .get(format!("{}/{path}", server.https))
                .header("x-principal-iss", ISSUER)
                .header("x-principal-sub", Uuid::new_v4().to_string())
                .header(name, "second")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}/{name}");
        }
    }
}

#[tokio::test]
async fn principal_headers_are_ignored_when_mesh_mode_is_off() {
    install_crypto();
    let pki = generate_pki();
    let server = spawn(&pki, "").await;
    let gateway = client(&pki, Some(&pki.gateway_identity));

    let response =
        get_with_principal(&gateway, &format!("{}/me", server.https), Uuid::new_v4()).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
