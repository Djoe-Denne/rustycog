pub mod builder;
pub mod error;
pub mod extractors;
mod jwks;
pub mod jwt;
pub mod jwt_handler;
mod mesh_principal;
pub mod middleware_auth;
pub mod middleware_permission;
mod owned_server;
mod peer;
pub mod session_liveness;
mod tls;
pub mod tracing_middleware;
mod workload_tls;

pub use builder::{serve_router, AppState, RouteBuilder};
pub use error::{GenericHttpError, ValidationError};
pub use extractors::ValidatedJson;
pub use jwks::LocalJwksSeed;
pub use jwt::TokenClaims;
pub use jwt_handler::{
    JwtPrincipal, UserIdExtractionHandler, UserIdExtractor, VerifiedPrincipal, ACCESS_TOKEN_TYP,
};
pub use middleware_auth::{
    auth_middleware, optional_auth_middleware, AuthPrincipal, AuthUser, OptionalAuthPrincipal,
    OptionalAuthUser,
};
pub use owned_server::{
    start_router_owned, HttpShutdownBudget, HttpShutdownReport, OwnedHttpServer,
};
pub use peer::{PeerSanGuard, PeerWorkloadIdentity};
pub use session_liveness::{
    HttpSessionLivenessChecker, SessionLivenessChecker, SessionLivenessDecision,
    SessionLivenessError, SessionLivenessOutcome, SessionLivenessQuery,
};
pub use tls::PeerClientCertificate;
pub use tracing_middleware::{
    get_correlation_id, get_request_id, tracing_middleware, X_CORRELATION_ID, X_REQUEST_ID,
};
pub use workload_tls::{start_workload_router_owned, WorkloadTlsReload};

use axum::{
    http::StatusCode,
    response::{IntoResponse, Json},
};
use serde_json::json;

/// Health check handler
pub async fn health_check() -> &'static str {
    "OK"
}

/// Handle panic in middleware.
///
/// `err` is taken by value because [`tower_http::catch_panic::CatchPanicLayer`]
/// delivers ownership of the panic payload.
#[allow(clippy::needless_pass_by_value)]
pub fn handle_panic(err: Box<dyn std::any::Any + Send + 'static>) -> axum::response::Response {
    let details = err
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| err.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .unwrap_or_else(|| "Unknown panic".to_string());

    tracing::error!("Service panicked: {}", details);

    let body = Json(json!({
        "error": {
            "message": "Internal server error",
            "status": 500,
        }
    }));

    (StatusCode::INTERNAL_SERVER_ERROR, body).into_response()
}
