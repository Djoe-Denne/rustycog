//! Synthetic peer certificates on real loopback listeners. No application secrets.

use super::{identity_pem, install_crypto, new_ca, write_pem};
use axum::{routing::get, Extension, Router};
use rcgen::{
    Certificate, CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyPair, KeyUsagePurpose,
};
use reqwest::{Client, StatusCode};
use rustycog_framework::command::{CommandRegistry, GenericCommandService};
use rustycog_framework::config::ServerConfig;
use rustycog_framework::http::{
    start_router_owned, AppState, HttpShutdownBudget, OwnedHttpServer, PeerClientCertificate,
    PeerSanGuard, RouteBuilder, UserIdExtractor,
};
use rustycog_framework::permission::InMemoryPermissionChecker;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use x509_parser::time::ASN1Time;

#[path = "pooled_reload.rs"]
mod pooled_reload;

type Leaf = (Certificate, KeyPair);

struct Mesh {
    dir: tempfile::TempDir,
    ca: Certificate,
    key: KeyPair,
}

impl Mesh {
    fn new() -> Self {
        install_crypto();
        let (ca, key) = new_ca("test workload CA");
        Self {
            dir: tempfile::tempdir().unwrap(),
            ca,
            key,
        }
    }

    fn leaf(&self, names: &[&str], usage: ExtendedKeyUsagePurpose, age: u64, ttl: u64) -> Leaf {
        let names = names
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>();
        let mut params = CertificateParams::new(names).unwrap();
        // All clients have this CN, including clients with no matching DNS SAN.
        params.distinguished_name.push(DnType::CommonName, "hive");
        params.not_before = ASN1Time::now().to_datetime() - Duration::from_secs(age);
        params.not_after = params.not_before + Duration::from_secs(ttl);
        params.key_usages.push(KeyUsagePurpose::DigitalSignature);
        params.extended_key_usages.push(usage);
        let key = KeyPair::generate().unwrap();
        (params.signed_by(&key, &self.ca, &self.key).unwrap(), key)
    }

    fn config(&self) -> ServerConfig {
        let (cert, key) = self.leaf(
            &["localhost", "127.0.0.1"],
            ExtendedKeyUsagePurpose::ServerAuth,
            30,
            3600,
        );
        let dir = self.dir.path();
        ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            tls_enabled: true,
            tls_port: 0,
            tls_cert_path: write_pem(&dir.join("server.crt"), &cert.pem()),
            tls_key_path: write_pem(&dir.join("server.key"), &key.serialize_pem()),
            tls_client_ca_path: write_pem(&dir.join("ca.crt"), &self.ca.pem()),
            tls_require_client_cert: false,
        }
    }

    fn client(&self, identity: Option<&Leaf>) -> Client {
        let mut builder = Client::builder()
            .use_rustls_tls()
            .tls_built_in_root_certs(false)
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .add_root_certificate(reqwest::Certificate::from_der(self.ca.der()).unwrap());
        if let Some((cert, key)) = identity {
            let pem = identity_pem(cert, key);
            builder = builder.identity(reqwest::Identity::from_pem(&pem).unwrap());
        }
        builder.build().unwrap()
    }

    fn caller(&self, names: &[&str]) -> Client {
        let identity = self.leaf(names, ExtendedKeyUsagePurpose::ClientAuth, 30, 3600);
        self.client(Some(&identity))
    }
}

async fn stop(mut server: OwnedHttpServer) {
    let now = Instant::now();
    server.request_shutdown(
        HttpShutdownBudget::new(now + Duration::from_secs(2), now + Duration::from_secs(4))
            .unwrap(),
    );
    assert!(!server.join().await.unwrap().forced);
}

fn routes() -> Router {
    let state = AppState::new(
        Arc::new(GenericCommandService::new(Arc::new(
            CommandRegistry::default(),
        ))),
        UserIdExtractor::from_resolved_secret("synthetic-sdk-fixture").unwrap(),
        Arc::new(InMemoryPermissionChecker::new()),
    );
    let raw = Router::new()
        .route(
            "/limited",
            get(|| async { "raw" }).route_layer(PeerSanGuard::new(&["telegraph"])),
        )
        .route("/open", get(|| async { "open" }));
    RouteBuilder::new(state)
        .get("/work", || async { "read" })
        .require_peer_san(&["hive"])
        .post("/work", || async { "write" })
        .require_peer_san(&["telegraph"])
        .get("/auth", || async { "signed in" })
        .authenticated()
        .require_peer_san(&["hive"])
        .get("/optional", || async { "optional" })
        .require_peer_san(&["hive"])
        .might_be_authenticated()
        .get("/closed", || async { "closed" })
        .require_peer_san(&[])
        .get("/malformed", || async { "malformed" })
        .require_peer_san(&["hive", "*.test"])
        .get("/either", || async { "either" })
        .require_peer_san(&["hive", "telegraph"])
        .get("/both", || async { "both" })
        .require_peer_san(&["hive"])
        .require_peer_san(&["telegraph"])
        .get("/before-nest", || async { "signed in" })
        .nest("/raw", raw)
        .authenticated()
        .health_check()
        .into_router()
}

#[tokio::test]
async fn san_guards_are_local_to_each_method_and_run_before_authentication() {
    let ok = StatusCode::OK;
    let forbidden = StatusCode::FORBIDDEN;
    let mesh = Mesh::new();
    let server = start_router_owned(routes(), mesh.config()).await.unwrap();
    let origin = format!("https://{}", server.local_addrs()[0]);
    let hive = mesh.caller(&["hive"]);
    let telegraph = mesh.caller(&["telegraph"]);
    let bare = mesh.client(None);
    for (client, path, status) in [
        (&hive, "work", ok),
        (&telegraph, "work", forbidden),
        (&bare, "work", forbidden),
        (&hive, "auth", StatusCode::UNAUTHORIZED),
        (&telegraph, "auth", forbidden),
        (&hive, "optional", ok),
        (&bare, "optional", forbidden),
        (&hive, "closed", forbidden),
        (&hive, "malformed", forbidden),
        (&hive, "either", ok),
        (&telegraph, "either", ok),
        (&hive, "both", forbidden),
        (&telegraph, "both", forbidden),
        (&bare, "before-nest", StatusCode::UNAUTHORIZED),
        (&hive, "raw/limited", forbidden),
        (&telegraph, "raw/limited", ok),
        (&bare, "raw/open", ok),
        (&bare, "health", ok),
    ] {
        let response = client.get(format!("{origin}/{path}")).send().await.unwrap();
        assert_eq!(response.status(), status, "GET /{path}");
    }
    let url = format!("{origin}/work");
    assert_eq!(hive.post(&url).send().await.unwrap().status(), forbidden);
    assert_eq!(telegraph.post(&url).send().await.unwrap().status(), ok);
    let response = hive
        .get(&url)
        .header("X-Principal-Other", "not-a-gateway")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), forbidden);
    let gateway = mesh.caller(&["envoy-mesh", "hive"]);
    let response = gateway
        .get(&url)
        .header("x-principal-iss", "https://issuer.example")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), forbidden, "this route only admits hive");
    stop(server).await;
}

#[tokio::test]
async fn only_an_exact_dns_san_on_a_verified_short_lived_leaf_grants_access() {
    let mesh = Mesh::new();
    let server = start_router_owned(routes(), mesh.config()).await.unwrap();
    let url = format!("https://{}/work", server.local_addrs()[0]);
    let invalid: &[&[&str]] = &[
        &[],
        &["hive.test"],
        &["otherhive"],
        &["*.hive"],
        &["127.0.0.1"],
    ];
    for names in invalid {
        let response = mesh.caller(names).get(&url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{names:?}");
    }
    let extended = mesh.leaf(&["hive"], ExtendedKeyUsagePurpose::ClientAuth, 30, 3601);
    let response = mesh.client(Some(&extended)).get(&url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let expired = mesh.leaf(&["hive"], ExtendedKeyUsagePurpose::ClientAuth, 120, 60);
    assert!(mesh.client(Some(&expired)).get(&url).send().await.is_err());
    let response = mesh.caller(&["HIVE"]).get(&url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    stop(server).await;
}

#[tokio::test]
async fn request_der_and_forwarded_headers_are_not_connection_evidence() {
    let mesh = Mesh::new();
    let (cert, _) = mesh.leaf(&["hive"], ExtendedKeyUsagePurpose::ClientAuth, 30, 3600);
    let app = routes().layer(Extension(PeerClientCertificate {
        der: cert.der().to_vec(),
    }));
    let server = start_router_owned(app, mesh.config()).await.unwrap();
    let response = mesh
        .client(None)
        .get(format!("https://{}/work", server.local_addrs()[0]))
        .header("x-forwarded-client-cert", "DNS=hive")
        .bearer_auth("synthetic")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    stop(server).await;
}
