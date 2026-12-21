use crate::rustycog_command::GenericCommandService;
use crate::rustycog_config::ServerConfig;
use crate::rustycog_permission::{Permission, PermissionChecker};
use axum::{http::HeaderName, middleware, Router};
use std::net::SocketAddr;
use std::sync::Arc;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::propagate_header::PropagateHeaderLayer;

use super::middleware_permission::{
    optional_permission_middleware, permission_middleware, PermissionGuard,
};
use super::peer::PeerSanGuard;
use super::{
    handle_panic, health_check,
    jwt_handler::UserIdExtractor,
    middleware_auth::{auth_middleware, optional_auth_middleware},
    tracing_middleware::{tracing_middleware, X_CORRELATION_ID},
};

/// Application state for HTTP handlers
#[derive(Clone)]
pub struct AppState {
    pub running: bool,
    /// Command service for handling commands with cross-cutting concerns
    pub command_service: Arc<GenericCommandService>,
    /// User ID extractor for authentication
    pub user_id_extractor: Arc<UserIdExtractor>,
    /// Centralized permission checker (OpenFGA-backed in production)
    pub permission_checker: Arc<dyn PermissionChecker>,
}

impl AppState {
    /// Create a new `AppState`
    pub fn new(
        command_service: Arc<GenericCommandService>,
        user_id_extractor: UserIdExtractor,
        permission_checker: Arc<dyn PermissionChecker>,
    ) -> Self {
        Self {
            running: false,
            command_service,
            user_id_extractor: Arc::new(user_id_extractor),
            permission_checker,
        }
    }
}

/// Fluent route builder for creating HTTP routes
pub struct RouteBuilder {
    router: Router<AppState>,
    state: AppState,
    current_path: Option<String>,
    current_layer: Option<axum::routing::MethodRouter<AppState>>,
    // None: no auth, Some(true): require auth, Some(false): optional auth
    pending_auth: Option<bool>,
    pending_peers: Vec<PeerSanGuard>,
}

impl RouteBuilder {
    /// Create a new route builder
    #[must_use]
    pub fn new(state: AppState) -> Self {
        Self {
            router: Router::new(),
            state,
            current_path: None,
            current_layer: None,
            pending_auth: None,
            pending_peers: Vec::new(),
        }
    }

    /// Add a route with a method router
    fn push_current(&mut self) {
        if let (Some(path), Some(layer)) = (self.current_path.take(), self.current_layer.take()) {
            let mut layer = layer;
            // Workload admission wraps authentication, which wraps permissions.
            if let Some(require_auth) = self.pending_auth.take() {
                layer = if require_auth {
                    layer.route_layer(middleware::from_fn_with_state(
                        self.state.user_id_extractor.clone(),
                        auth_middleware,
                    ))
                } else {
                    layer.route_layer(middleware::from_fn_with_state(
                        self.state.user_id_extractor.clone(),
                        optional_auth_middleware,
                    ))
                };
            }
            for guard in self.pending_peers.drain(..) {
                layer = layer.route_layer(guard);
            }
            let router = std::mem::take(&mut self.router);
            self.router = router.route(&path, layer);
        }
    }

    #[must_use]
    pub fn route(
        mut self,
        path: &str,
        method_router: axum::routing::MethodRouter<AppState>,
    ) -> Self {
        self.push_current();
        self.current_path = Some(path.to_string());
        self.current_layer = Some(method_router);
        self
    }

    /// Add a GET route
    #[must_use]
    pub fn get<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, AppState>,
        T: 'static,
    {
        self.push_current();
        self.current_path = Some(path.to_string());
        self.current_layer = Some(axum::routing::get(handler));
        self
    }

    /// Add a POST route
    #[must_use]
    pub fn post<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, AppState>,
        T: 'static,
    {
        self.push_current();
        self.current_path = Some(path.to_string());
        self.current_layer = Some(axum::routing::post(handler));
        self
    }

    /// Add a PUT route
    #[must_use]
    pub fn put<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, AppState>,
        T: 'static,
    {
        self.push_current();
        self.current_path = Some(path.to_string());
        self.current_layer = Some(axum::routing::put(handler));
        self
    }

    /// Add a DELETE route
    #[must_use]
    pub fn delete<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, AppState>,
        T: 'static,
    {
        self.push_current();
        self.current_path = Some(path.to_string());
        self.current_layer = Some(axum::routing::delete(handler));
        self
    }

    /// Add a PATCH route
    #[must_use]
    pub fn patch<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, AppState>,
        T: 'static,
    {
        self.push_current();
        self.current_path = Some(path.to_string());
        self.current_layer = Some(axum::routing::patch(handler));
        self
    }

    /// Add a health check endpoint
    #[must_use]
    pub fn health_check(mut self) -> Self {
        self.push_current();
        self.router = self
            .router
            .route("/health", axum::routing::get(health_check));
        self
    }

    /// Add nested routes with a prefix. This leaves the current method router
    /// pending, so its auth and peer guards never apply to the nested router.
    #[must_use]
    pub fn nest(mut self, prefix: &str, router: Router<AppState>) -> Self {
        self.router = self.router.nest(prefix, router);
        self
    }

    /// Build the final router with panic handling.
    ///
    /// # Panics
    ///
    /// Panics if [`X_CORRELATION_ID`] is not a valid HTTP header name. The
    /// constant is a compile-time literal and must remain a valid header.
    pub fn into_router(mut self) -> Router
    where
        AppState: Clone + Send + Sync + 'static,
    {
        // Push any pending route being built
        self.push_current();

        self.router
            .layer(CatchPanicLayer::custom(handle_panic))
            .layer(PropagateHeaderLayer::new(HeaderName::from_static(
                X_CORRELATION_ID,
            )))
            .layer(middleware::from_fn(tracing_middleware))
            .layer(PeerSanGuard::provenance())
            .with_state(self.state)
    }

    /// Build and serve the final router.
    ///
    /// # Errors
    ///
    /// Returns an error if the listen address is invalid, TLS certificates
    /// cannot be loaded, the socket cannot be bound, or the server fails while
    /// serving.
    pub async fn build(self, config: ServerConfig) -> anyhow::Result<()>
    where
        AppState: Clone + Send + Sync + 'static,
    {
        serve_router(self.into_router(), config).await
    }
}

/// Serve an already-built Axum router using the configured HTTP/TLS listener.
///
/// When TLS is enabled and `port` is a distinct non-zero value from `tls_port`,
/// both HTTP (`port`) and HTTPS (`tls_port`) are bound concurrently. When
/// `port == 0` or `port == tls_port`, only HTTPS is bound (TLS-only, used by
/// listeners that replaced HTTP in place).
///
/// # Errors
///
/// Returns an error if the listen address is invalid, TLS certificates cannot
/// be loaded, the socket cannot be bound, or the server fails while serving.
pub async fn serve_router(app: Router, config: ServerConfig) -> anyhow::Result<()> {
    let app = app.layer(PeerSanGuard::provenance());
    if config.tls_enabled {
        super::tls::install_crypto_provider();
        let dual_bind = config.port != 0 && config.port != config.tls_port;
        if dual_bind {
            tracing::info!(
                "Starting HTTP server on {}:{} and HTTPS server on {}:{}",
                config.host,
                config.port,
                config.host,
                config.tls_port
            );
            let https = serve_https(app.clone(), &config);
            let http = serve_http(app, config.port, &config.host);
            tokio::try_join!(http, https)?;
        } else {
            tracing::info!(
                "Starting HTTPS server on {}:{}",
                config.host,
                config.tls_port
            );
            serve_https(app, &config).await?;
        }
    } else {
        let port = config.actual_port();
        tracing::info!("Starting HTTP server on {}:{}", config.host, port);
        serve_http(app, port, &config.host).await?;
    }

    Ok(())
}

async fn serve_http(app: Router, port: u16, host: &str) -> anyhow::Result<()> {
    let addr: SocketAddr = format!("{host}:{port}").parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

async fn serve_https(app: Router, config: &ServerConfig) -> anyhow::Result<()> {
    if config.tls_require_client_cert && config.tls_client_ca_path.is_empty() {
        anyhow::bail!("tls_require_client_cert requires tls_client_ca_path (fail-closed)");
    }
    let addr: SocketAddr = format!("{}:{}", config.host, config.tls_port).parse()?;
    if config.tls_client_ca_path.is_empty() {
        let tls_config = axum_server::tls_rustls::RustlsConfig::from_pem_file(
            &config.tls_cert_path,
            &config.tls_key_path,
        )
        .await?;
        axum_server::bind_rustls(addr, tls_config)
            .serve(app.into_make_service_with_connect_info::<SocketAddr>())
            .await?;
    } else {
        let tls_config = super::tls::rustls_config_with_client_auth(config)?;
        axum_server::bind(addr)
            .acceptor(super::tls::PeerClientCertAcceptor::new(tls_config))
            .serve(app.into_make_service_with_connect_info::<SocketAddr>())
            .await?;
    }
    Ok(())
}

impl RouteBuilder {
    /// Require a verified, short-lived TLS peer with an exact DNS SAN in
    /// `allowed` for the current method router. Repeated guards all apply.
    /// Use [`PeerSanGuard`] directly on nested routers.
    ///
    /// # Panics
    ///
    /// Panics during setup if there is no current method router to protect.
    #[must_use]
    pub fn require_peer_san(mut self, allowed: &[&str]) -> Self {
        assert!(
            self.current_layer.is_some(),
            "require_peer_san must follow a route"
        );
        self.pending_peers.push(PeerSanGuard::new(allowed));
        self
    }

    /// Mark the current route as requiring authentication
    #[must_use]
    pub const fn authenticated(mut self) -> Self {
        self.pending_auth = Some(true);
        self
    }

    /// Mark the current route as allowing optional authentication
    #[must_use]
    pub const fn might_be_authenticated(mut self) -> Self {
        self.pending_auth = Some(false);
        self
    }

    /// Attach a centralized permission guard to the current route.
    ///
    /// `object_type` must match an `OpenFGA` type defined in `openfga/model.fga`
    /// (e.g. `"organization"`, `"project"`, `"component"`, `"notification"`).
    /// The middleware extracts the deepest UUID path segment and builds a
    /// `ResourceRef` of that type, then calls
    /// `AppState.permission_checker.check(...)`.
    ///
    /// For nested routes whose last UUID is not the object you want to check
    /// (e.g. `/orgs/{organization_id}/members/{user_id}` typed as
    /// `"organization"`), use [`Self::with_permission_on_param`].
    #[must_use]
    pub fn with_permission_on(self, required: Permission, object_type: &'static str) -> Self {
        let guard = PermissionGuard {
            required,
            object_type,
            checker: self.state.permission_checker.clone(),
            path_template: None,
            resource_param: None,
        };
        self.attach_permission_guard(guard)
    }

    /// Like [`Self::with_permission_on`], but binds the `OpenFGA` object id from
    /// a named path parameter on the current route template.
    ///
    /// Fail-closed (403) when the parameter is missing or not a UUID.
    #[must_use]
    pub fn with_permission_on_param(
        self,
        required: Permission,
        object_type: &'static str,
        resource_param: &'static str,
    ) -> Self {
        let guard = PermissionGuard {
            required,
            object_type,
            checker: self.state.permission_checker.clone(),
            path_template: self.current_path.clone(),
            resource_param: Some(resource_param),
        };
        self.attach_permission_guard(guard)
    }

    fn attach_permission_guard(mut self, guard: PermissionGuard) -> Self {
        let guard = Arc::new(guard);
        if let Some(layer) = self.current_layer.take() {
            self.current_layer = Some(if self.pending_auth == Some(false) {
                layer.route_layer(middleware::from_fn_with_state(
                    guard,
                    optional_permission_middleware,
                ))
            } else {
                layer.route_layer(middleware::from_fn_with_state(guard, permission_middleware))
            });
        }
        self
    }
}

#[cfg(test)]
mod security_configuration_tests {
    use super::*;

    /// Required mTLS without a client CA must fail closed before any listener
    /// bind or certificate load, on the TLS-only branch (`port == tls_port`).
    #[tokio::test]
    async fn required_mtls_without_client_ca_fails_before_listener_or_cert_loading() {
        let config = ServerConfig {
            port: 0,
            tls_port: 0,
            tls_enabled: true,
            tls_require_client_cert: true,
            tls_client_ca_path: String::new(),
            tls_cert_path: String::new(),
            tls_key_path: String::new(),
            ..ServerConfig::default()
        };

        // Equal (zero) ports select the TLS-only branch: no concurrent HTTP
        // socket can start, and the guard must reject before any cert load.
        let result = serve_router(Router::new(), config).await;

        let err = result.expect_err("required mTLS without a client CA must fail closed");
        assert!(
            err.to_string().contains("fail-closed"),
            "expected the fail-closed mTLS guard error, got: {err}"
        );
    }
}
