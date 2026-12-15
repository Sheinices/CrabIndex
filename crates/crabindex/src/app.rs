// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! HTTP application: route table and middleware pipeline.
//!
//! Pipeline, outermost first:
//! 1. panic → `500 {"error":"internal server error"}`
//! 2. CORS (public/search API only; never on admin, `/dev/`, `/cron/`, `/jsondb`, `/api/v1.0/config`)
//! 3. response compression (gzip, br)
//! 4. network capture (TCP peer; proxy headers trusted only from loopback / `trustedProxies`)
//! 5. WAF (lists, bans, User-Agent, trap paths, rate limit; request log)
//! 6. security headers
//! 7. `/openapi.yaml`, `/swagger/v1/swagger.json`, Swagger UI
//! 8. admin panel gate, session and API path rewriting (under `admin.path`)
//! 9. static files from `wwwroot/` (when `web: true`; never `wwwroot/admin/**`)
//! 10. authorization (apikey/devkey policies, `/cron/` request log)
//! 11. normalisation (lowercase path and query names) → router

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::{from_fn, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use std::any::Any;
use tower::ServiceBuilder;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;

use crate::{admin, config_api, controllers, normalize, openapi, security, static_files, waf};

pub fn internal_error_response() -> Response {
    let mut r = (
        StatusCode::INTERNAL_SERVER_ERROR,
        "{\"error\":\"internal server error\"}",
    )
        .into_response();
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    r
}

fn panic_response(err: Box<dyn Any + Send + 'static>) -> Response<Body> {
    let msg = err
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| err.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_else(|| "unknown panic".into());
    crab_core::log::error(
        crab_core::log::cat::HOST,
        format!("[fatal] request handler panicked: {msg}"),
    );
    internal_error_response()
}

/// Routes of the server itself plus every feature crate.
pub fn api_router() -> Router {
    Router::new()
        .merge(controllers::home::router())
        .merge(controllers::health::router())
        .merge(config_api::router())
        .merge(crab_cloudflare::router())
        .merge(crab_trackers_a::router())
        .merge(crab_trackers_b::router())
        .merge(crab_trackers_c::router())
        .merge(crab_trackers_d::router())
        .merge(crab_trackers_e::router())
        .merge(crab_search::router())
        .merge(crab_tracks::router())
        .merge(crab_ops::router())
        .fallback(|| async { StatusCode::NOT_FOUND })
}

/// True for paths that must never expose cross-origin CORS headers:
/// - always for `/dev/`, `/cron/`, `/jsondb`, `/api/v1.0/config`;
/// - for the admin panel once the caller presents a valid gate cookie (requests without the
///   gate cookie stay indistinguishable from unknown routes, preventing path enumeration).
fn is_cors_forbidden(req: &Request) -> bool {
    let path = req.uri().path();
    if security::registry::is_restricted_admin_path(path) {
        return true;
    }
    let c = crate::conf();
    if c.admin.enable && !c.admin.token.is_empty() {
        let base = c.admin_path();
        if admin::classify(path, &base).is_some()
            && admin::has_gate_cookie(req.headers(), &base, &c.admin.token)
        {
            return true;
        }
    }
    false
}

/// Scoped CORS: public/search API mirrors Origin for media players (Lampa, Prisma, web apps);
/// admin (with gate), `/dev/`, `/cron/`, `/jsondb` and `/api/v1.0/config` never emit CORS headers.
async fn cors_mw(req: Request, next: Next) -> Response {
    if is_cors_forbidden(&req) {
        return next.run(req).await;
    }
    let origin = req.headers().get(header::ORIGIN).cloned();
    let is_preflight = req.method() == Method::OPTIONS
        && origin.is_some()
        && req
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);

    if is_preflight {
        let mut r = StatusCode::NO_CONTENT.into_response();
        let h = r.headers_mut();
        if let Some(o) = origin {
            h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, o);
            h.insert(
                header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
                HeaderValue::from_static("true"),
            );
        }
        if let Some(m) = req.headers().get(header::ACCESS_CONTROL_REQUEST_METHOD) {
            h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, m.clone());
        }
        if let Some(ah) = req.headers().get(header::ACCESS_CONTROL_REQUEST_HEADERS) {
            h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, ah.clone());
        }
        if req
            .headers()
            .get("access-control-request-private-network")
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"true"))
        {
            h.insert(
                header::HeaderName::from_static("access-control-allow-private-network"),
                HeaderValue::from_static("true"),
            );
        }
        h.insert(
            header::VARY,
            HeaderValue::from_static(
                "origin, access-control-request-method, access-control-request-headers, access-control-request-private-network",
            ),
        );
        return r;
    }

    let mut resp = next.run(req).await;
    // A cached response to a request without Origin must not be reused for a CORS request.
    let h = resp.headers_mut();
    h.append(header::VARY, HeaderValue::from_static("origin"));
    if let Some(o) = origin {
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, o);
        h.insert(
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
    }
    resp
}

/// Wrap a router with the full middleware pipeline.
pub fn build_app(routes: Router) -> Router {
    // Path rewriting must happen before routing, so it wraps the router as a service.
    let inner = ServiceBuilder::new()
        .layer(from_fn(normalize::normalize_request))
        .service(routes);

    Router::new()
        .fallback_service(inner)
        .layer(from_fn(security::authorization))
        .layer(from_fn(static_files::static_files_mw))
        .layer(from_fn(admin::admin_mw))
        .layer(from_fn(openapi::openapi_mw))
        .layer(from_fn(security::security_headers_mw))
        .layer(from_fn(waf::waf_mw))
        .layer(from_fn(security::capture_network))
        .layer(CompressionLayer::new())
        .layer(from_fn(cors_mw))
        .layer(CatchPanicLayer::custom(panic_response))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{ConnectInfo, RawQuery};
    use axum::http::{Method, Request};
    use axum::routing::get;
    use std::net::SocketAddr;
    use tower::ServiceExt;

    async fn boom() -> &'static str {
        panic!("boom")
    }

    fn test_routes() -> Router {
        Router::new()
            .route(
                "/cron/rutor/parsealltask",
                get(|RawQuery(q): RawQuery| async move { q.unwrap_or_default() }),
            )
            .route("/api/v1.0/torrents", get(|| async { "ok" }))
            .route("/boom", get(boom))
            .merge(controllers::health::router())
            .fallback(|| async { StatusCode::NOT_FOUND })
    }

    async fn call(uri: &str, peer: &str, headers: &[(&str, &str)]) -> Response {
        let app = build_app(test_routes());
        let mut req = Request::builder().method(Method::GET).uri(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let mut req = req.body(Body::empty()).unwrap();
        req.extensions_mut().insert(ConnectInfo::<SocketAddr>(
            format!("{peer}:5555").parse().unwrap(),
        ));
        app.oneshot(req).await.unwrap()
    }

    async fn body(r: Response) -> String {
        String::from_utf8(
            axum::body::to_bytes(r.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn case_insensitive_routing_and_query_names() {
        let r = call("/Cron/Rutor/ParseAllTask?Page=2&Name=AbC", "127.0.0.1", &[]).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(
            r.headers()
                .get("access-control-allow-private-network")
                .is_none(),
            "dev/cron routes must not emit Private-Network CORS header"
        );
        assert_eq!(body(r).await, "page=2&name=AbC");
    }

    #[tokio::test]
    async fn dev_paths_denied_from_public_peer_and_no_cors() {
        let r = call(
            "/cron/rutor/parsealltask",
            "203.0.113.9",
            &[("Origin", "https://evil.com")],
        )
        .await;
        assert!(r.status() == StatusCode::FORBIDDEN || r.status() == StatusCode::UNAUTHORIZED);
        assert!(r
            .headers()
            .get("access-control-allow-private-network")
            .is_none());
        assert!(r.headers().get("access-control-allow-origin").is_none());
    }

    #[tokio::test]
    async fn spoofed_xff_from_lan_peer_is_ignored_but_requires_devkey() {
        let r = call(
            "/cron/rutor/parsealltask",
            "192.168.1.10",
            &[("X-Forwarded-For", "127.0.0.1")],
        )
        .await;
        assert!(r.status().is_client_error());
    }

    #[tokio::test]
    async fn malformed_proxy_addresses_do_not_reach_local_routes() {
        let headers = [("X-Forwarded-For", "invalid")];
        let r = call("/health", "127.0.0.1", &headers).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let r = call("/health", "203.0.113.9", &headers).await;
        assert_eq!(r.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn health_has_security_headers_and_cors() {
        let r = call("/HEALTH", "10.0.0.2", &[("Origin", "http://example.com")]).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers().get("x-frame-options").unwrap(), "SAMEORIGIN");
        assert!(r.headers().get("content-security-policy").is_some());
        assert_eq!(
            r.headers().get("access-control-allow-origin").unwrap(),
            "http://example.com"
        );
        assert_eq!(
            r.headers().get("access-control-allow-credentials").unwrap(),
            "true"
        );
        assert_eq!(body(r).await, r#"{"status":"OK"}"#);
    }

    #[tokio::test]
    async fn public_cache_varies_by_origin_even_for_same_origin_gets() {
        let routes = Router::new().route(
            "/health",
            get(|| async { ([(header::VARY, "accept-language")], "ok") }),
        );
        for origin in [None, Some("https://player.example")] {
            let mut request = Request::builder().uri("/health");
            if let Some(value) = origin {
                request = request.header(header::ORIGIN, value);
            }
            let response = build_app(routes.clone())
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            let headers = response.headers();
            let vary: Vec<_> = headers
                .get_all(header::VARY)
                .iter()
                .flat_map(|v| v.to_str().unwrap().split(',').map(str::trim))
                .collect();
            assert!(vary.contains(&"accept-language"));
            assert!(vary.contains(&"origin"));
            assert_eq!(
                headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN),
                origin.is_some()
            );
        }
    }

    #[tokio::test]
    async fn preflight_varies_by_private_network_request() {
        let request = Request::builder()
            .method(Method::OPTIONS)
            .uri("/health")
            .header(header::ORIGIN, "https://player.example")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .header("access-control-request-private-network", "true")
            .body(Body::empty())
            .unwrap();
        let response = build_app(test_routes()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response.headers()["access-control-allow-private-network"],
            "true"
        );
        assert!(response.headers()[header::VARY]
            .to_str()
            .unwrap()
            .contains("access-control-request-private-network"));
    }

    #[tokio::test]
    async fn trailing_slash_and_unknown_route() {
        assert_eq!(
            call("/health/", "10.0.0.2", &[]).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            call("/nope", "10.0.0.2", &[]).await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn panic_becomes_json_500() {
        let r = call("/boom", "10.0.0.2", &[]).await;
        assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body(r).await, r#"{"error":"internal server error"}"#);
    }

    #[tokio::test]
    async fn swagger_ui_has_security_headers_and_csp() {
        let r = call("/swagger", "10.0.0.2", &[]).await;
        assert_eq!(r.status(), StatusCode::MOVED_PERMANENTLY);
        let r = call("/swagger/index.html", "10.0.0.2", &[]).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers().get("x-frame-options").unwrap(), "SAMEORIGIN");
        assert_eq!(
            r.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert!(r
            .headers()
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("cdn.jsdelivr.net"));
        assert!(body(r)
            .await
            .contains("cdn.jsdelivr.net/npm/swagger-ui-dist"));
    }
}
