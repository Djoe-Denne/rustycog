use super::{stop, Leaf, Mesh};
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use axum::{routing::get, Extension, Router};
use hyper::client::conn::http2;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rcgen::ExtendedKeyUsagePurpose::{ClientAuth, ServerAuth};
use rustls::pki_types::{PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use rustycog_framework::config::ServerConfig;
use rustycog_framework::http::{
    start_workload_router_owned, PeerClientCertificate, PeerSanGuard, PeerWorkloadIdentity,
};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Notify};
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

fn required(mesh: &Mesh) -> ServerConfig {
    let mut config = mesh.config();
    config.tls_require_client_cert = true;
    config
}

fn replace_leaf(config: &ServerConfig, (cert, key): &Leaf) {
    std::fs::write(&config.tls_cert_path, cert.pem()).unwrap();
    std::fs::write(&config.tls_key_path, key.serialize_pem()).unwrap();
}

fn guarded() -> Router {
    Router::new()
        .route("/work", get(|| async { "received" }))
        .route_layer(PeerSanGuard::new(&["hive"]))
}

#[tokio::test]
async fn strict_listener_requires_mtls_and_explicit_server_trust_before_bind() {
    async fn refused(cfg: ServerConfig, name: &str, trust: &str, reason: &str) {
        assert!(start_workload_router_owned(guarded(), cfg, name, trust)
            .await
            .is_err_and(|error| error.to_string().contains(reason)));
    }

    let mesh = Mesh::new();
    let cfg = required(&mesh);
    let foreign_mesh = Mesh::new();
    let foreign = foreign_mesh.config();
    let trust = &cfg.tls_client_ca_path;
    let mut optional = cfg.clone();
    optional.tls_require_client_cert = false;
    refused(
        optional,
        "localhost",
        trust,
        "mandatory client certificates",
    )
    .await;
    let mut dual = cfg.clone();
    dual.port = 38443;
    refused(dual, "localhost", trust, "TLS-only binding").await;
    let mut plain = cfg.clone();
    plain.tls_enabled = false;
    refused(plain, "localhost", trust, "TLS-only binding").await;
    refused(cfg.clone(), "other", trust, "wrong workload server DNS SAN").await;
    refused(cfg.clone(), "*", trust, "invalid workload DNS SAN").await;
    refused(
        cfg,
        "localhost",
        &foreign.tls_client_ca_path,
        "invalid workload server chain",
    )
    .await;
}

#[tokio::test]
async fn strict_listener_enforces_client_lifetime_without_a_route_guard() {
    let mesh = Mesh::new();
    let cfg = required(&mesh);
    let app = Router::new().route("/work", get(|| async { "received" }));
    let (server, _reload) =
        start_workload_router_owned(app, cfg.clone(), "localhost", &cfg.tls_client_ca_path)
            .await
            .unwrap();
    let url = format!("https://{}/work", server.local_addrs()[0]);
    for (lifetime, expected) in [(3600, StatusCode::OK), (3601, StatusCode::FORBIDDEN)] {
        let leaf = mesh.leaf(&["hive"], ClientAuth, 30, lifetime);
        let response = mesh.client(Some(&leaf)).get(&url).send().await.unwrap();
        assert_eq!(response.status(), expected);
    }
    stop(server).await;
}

#[tokio::test]
async fn server_issuance_trust_does_not_authorize_client_certificates() {
    let serving = Mesh::new();
    let callers = Mesh::new();
    let mut cfg = required(&serving);
    let server_ca = cfg.tls_client_ca_path.clone();
    cfg.tls_client_ca_path = callers.config().tls_client_ca_path;
    let (server, _reload) = start_workload_router_owned(guarded(), cfg, "localhost", &server_ca)
        .await
        .unwrap();
    let url = format!("https://{}/work", server.local_addrs()[0]);
    let caller = callers.leaf(&["hive"], ClientAuth, 30, 600);
    let client = serving.client(Some(&caller));
    let response = client.get(&url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(serving.caller(&["hive"]).get(&url).send().await.is_err());
    stop(server).await;
}

#[tokio::test]
async fn refused_replacements_leave_the_valid_generation_on_new_connections() {
    let mesh = Mesh::new();
    let cfg = required(&mesh);
    let (server, mut reload) =
        start_workload_router_owned(guarded(), cfg.clone(), "localhost", &cfg.tls_client_ca_path)
            .await
            .unwrap();
    let url = format!("https://{}/work", server.local_addrs()[0]);
    let renewal = reload.renew_at_unix_seconds();
    assert_eq!(reload.expires_at_unix_seconds() - renewal, 1800);
    assert!((1..=3600).contains(&reload.workload_cert_expiry_seconds()));
    let foreign = Mesh::new();
    for leaf in [
        mesh.leaf(&["other"], ServerAuth, 30, 600),
        mesh.leaf(&["localhost"], ServerAuth, 120, 60),
        mesh.leaf(&["localhost"], ServerAuth, 30, 3601),
        mesh.leaf(&["localhost"], ClientAuth, 30, 600),
        foreign.leaf(&["localhost"], ServerAuth, 30, 600),
    ] {
        replace_leaf(&cfg, &leaf);
        assert!(reload.reload().is_err());
        assert_eq!(reload.renew_at_unix_seconds(), renewal);
    }

    let replacement = mesh.leaf(&["localhost"], ServerAuth, 30, 600);
    replace_leaf(&cfg, &replacement);
    std::fs::write(&cfg.tls_key_path, foreign.key.serialize_pem()).unwrap();
    assert!(reload.reload().is_err(), "mismatched key");
    replace_leaf(&cfg, &replacement);
    std::fs::write(&cfg.tls_client_ca_path, replacement.0.pem()).unwrap();
    assert!(reload.reload().is_err(), "leaf is not a CA");
    std::fs::write(&cfg.tls_client_ca_path, b"").unwrap();
    assert!(reload.reload().is_err(), "empty client trust");
    assert_eq!(reload.renew_at_unix_seconds(), renewal);
    let fresh = mesh.caller(&["hive"]).get(&url).send().await.unwrap();
    assert_eq!(fresh.status(), StatusCode::OK);
    assert!(mesh.client(None).get(&url).send().await.is_err());
    stop(server).await;
}

async fn connect(
    mesh: &Mesh,
    addr: SocketAddr,
) -> (
    http2::SendRequest<Body>,
    tokio::task::JoinHandle<Result<(), hyper::Error>>,
) {
    let mut roots = RootCertStore::empty();
    roots.add(mesh.ca.der().clone()).unwrap();
    let (cert, key) = mesh.leaf(&["hive"], ClientAuth, 30, 3600);
    let mut tls = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_client_auth_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
    tls.alpn_protocols = vec![b"h2".to_vec()];
    let stream = TlsConnector::from(Arc::new(tls))
        .connect(
            ServerName::try_from("localhost").unwrap(),
            TcpStream::connect(addr).await.unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stream.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
    let (sender, connection) = http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
        .await
        .unwrap();
    (sender, tokio::spawn(connection))
}

fn observed_routes(
    observed: mpsc::UnboundedSender<Arc<PeerWorkloadIdentity>>,
    release: Arc<Notify>,
) -> Router {
    let handler = move |Extension(peer): Extension<Arc<PeerWorkloadIdentity>>,
                        ConnectInfo(addr): ConnectInfo<SocketAddr>,
                        req: Request| {
        let observed = observed.clone();
        let release = release.clone();
        async move {
            assert!(addr.ip().is_loopback());
            assert!(req.extensions().get::<PeerClientCertificate>().is_none());
            observed.send(peer).unwrap();
            if req.uri().path() == "/hold" {
                release.notified().await;
            }
            StatusCode::OK
        }
    };
    Router::new()
        .route("/{stage}", get(handler))
        .route_layer(PeerSanGuard::new(&["hive"]))
}

fn request(path: &str) -> Request {
    hyper::Request::builder()
        .uri(format!("https://localhost/{path}"))
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn rotation_keeps_an_active_h2_stream_and_pins_the_connections_identity() {
    let mesh = Mesh::new();
    let cfg = required(&mesh);
    // Start at half-life so the real reload boundary needs no wall-clock wait.
    let due = mesh.leaf(&["localhost", "127.0.0.1"], ServerAuth, 1800, 3600);
    replace_leaf(&cfg, &due);
    let next = Mesh::new();
    let replacement = next.leaf(&["localhost", "127.0.0.1"], ServerAuth, 30, 1800);
    let (observed, mut pending) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let (server, mut reload) = start_workload_router_owned(
        observed_routes(observed, release.clone()),
        cfg.clone(),
        "localhost",
        &cfg.tls_client_ca_path,
    )
    .await
    .unwrap();
    let addr = server.local_addrs()[0];
    let (mut sender, driver) = timeout(Duration::from_secs(5), connect(&mesh, addr))
        .await
        .unwrap();
    let mut holding = sender.clone();
    let hold = async { holding.send_request(request("hold")).await.unwrap() };
    let rotate = async {
        let first = pending.recv().await.unwrap();
        assert!(reload.renew_at_unix_seconds() <= chrono::Utc::now().timestamp());
        replace_leaf(&cfg, &replacement);
        std::fs::write(&cfg.tls_client_ca_path, next.ca.pem()).unwrap();
        reload.reload().unwrap();
        assert!(reload.renew_at_unix_seconds() > chrono::Utc::now().timestamp());
        assert_eq!(
            reload.expires_at_unix_seconds() - reload.renew_at_unix_seconds(),
            900
        );
        let pooled = sender.send_request(request("work")).await.unwrap();
        assert_eq!(pooled.status(), StatusCode::OK);
        let second = pending.recv().await.unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        release.notify_one();
    };
    let (response, ()) = timeout(Duration::from_secs(8), async { tokio::join!(hold, rotate) })
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.version(), hyper::Version::HTTP_2);
    drop(response);
    drop(holding);
    drop(sender);
    let url = format!("https://{addr}/work");
    let retired = mesh.leaf(&["hive"], ClientAuth, 30, 3600);
    assert!(next.client(Some(&retired)).get(&url).send().await.is_err());
    let fresh = next.caller(&["hive"]).get(&url).send().await.unwrap();
    assert_eq!(fresh.status(), StatusCode::OK);
    stop(server).await;
    assert!(reload.reload().is_err(), "listener has stopped");
    timeout(Duration::from_secs(3), driver)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
