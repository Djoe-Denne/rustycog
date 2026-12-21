use super::tracing_middleware;
use crate::rustycog_http::middleware_permission::{
    optional_permission_middleware, permission_middleware, PermissionGuard,
};
use crate::rustycog_http::JwtPrincipal;
use crate::rustycog_permission::{InMemoryPermissionChecker, Permission, PrincipalPolicy};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::{middleware, routing::post, Extension, Router};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::fmt::format::FmtSpan;

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

const ROUTE: &str = "/invitations/{token}/accept";
const VALUE: &str = "synthetic-private-path-value";
const QUERY: &str = "synthetic-private-query-value";

async fn capture(app: Router, path: &str, expected: StatusCode) -> String {
    let output = Capture::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_span_events(FmtSpan::NEW)
        .finish();
    let request = Request::post(format!("{path}?field={QUERY}"))
        .body(Body::empty())
        .unwrap();
    let response = app
        .layer(middleware::from_fn(tracing_middleware))
        .oneshot(request)
        .with_subscriber(subscriber)
        .await
        .unwrap();
    assert_eq!(response.status(), expected);
    let bytes = output.0.lock().unwrap().clone();
    let log = String::from_utf8(bytes).unwrap();
    assert!(log.contains("http_request"));
    assert!(!log.contains(VALUE), "route value reached a trace");
    assert!(!log.contains(QUERY), "query value reached a trace");
    log
}

#[tokio::test]
async fn nested_route_and_not_found_spans_never_record_uri_values() {
    let routes = Router::new().route(ROUTE, post(|| async { StatusCode::NO_CONTENT }));
    let app = Router::new().nest("/hive/api", routes);
    let path = format!("/hive/api/invitations/{VALUE}/accept");
    let matched = capture(app.clone(), &path, StatusCode::NO_CONTENT).await;
    assert!(matched.contains("/hive/api/invitations/{token}/accept"));
    let fallback = capture(app, &format!("/unmatched/{VALUE}"), StatusCode::NOT_FOUND).await;
    assert!(fallback.contains("<unmatched>"));
}

#[tokio::test]
async fn permission_events_never_record_a_supplied_path_segment() {
    let guard = Arc::new(PermissionGuard {
        required: Permission::Read,
        object_type: "organization",
        checker: Arc::new(InMemoryPermissionChecker::new()),
        path_template: Some(ROUTE.to_owned()),
        resource_param: Some("token"),
    });
    let app = Router::new().route(ROUTE, post(|| async { StatusCode::NO_CONTENT }));
    let required = app.clone().route_layer(middleware::from_fn_with_state(
        guard.clone(),
        permission_middleware,
    ));
    let optional = app.route_layer(middleware::from_fn_with_state(
        guard,
        optional_permission_middleware,
    ));
    let path = format!("/invitations/{VALUE}/accept");
    let authenticated = required
        .clone()
        .layer(Extension(JwtPrincipal {
            iss: "https://org.example/iam".to_owned(),
            sub: uuid::Uuid::new_v4(),
            org: None,
        }))
        .layer(Extension(Arc::new(
            PrincipalPolicy::new("https://platform.example/iam", false).unwrap(),
        )));
    let refused = capture(authenticated, &path, StatusCode::FORBIDDEN).await;
    assert!(refused.contains("permission_middleware: no resource UUID in path"));
    assert!(refused.contains(ROUTE));
    for (app, expected) in [
        (required, StatusCode::UNAUTHORIZED),
        (optional, StatusCode::FORBIDDEN),
    ] {
        let log = capture(app, &path, expected).await;
        assert!(log.contains("permission_middleware: entering"));
        assert!(log.contains(ROUTE));
    }
}
