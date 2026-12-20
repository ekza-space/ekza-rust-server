use axum::http::{header, HeaderValue, Method};
use axum::middleware::map_response;
use axum::response::Response;
use axum::Router;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;

use crate::config::Config;
use crate::routes;
use crate::state::AppState;

/// REST + static routes. CORS is applied by the caller as the outermost layer
/// so that it also covers the Socket.IO service.
pub fn build_app(state: AppState, config: &Config) -> Router {
    let static_service = ServeDir::new(&config.static_dir)
        .fallback(ServeFile::new(format!("{}/index.html", config.static_dir)));

    let mut router = routes::router(state).layer(TraceLayer::new_for_http());
    if config.guest_rooms.is_some() {
        for path in ["assets", "avatars/defaults"] {
            router = router.nest(&format!("/{path}"), guest_assets(&config.static_dir, path));
        }
    }
    router.fallback_service(static_service)
}

// Only guest bundles have generated sidecars. Keep navigation, API responses
// and Socket.IO outside this service. Missing chunks must not return SPA HTML.
fn guest_assets(root: &str, relative_path: &str) -> Router {
    let assets = std::path::Path::new(root).join(relative_path);
    Router::new()
        .fallback_service(ServeDir::new(assets).precompressed_gzip())
        .layer(map_response(|mut response: Response| async move {
            response
                .headers_mut()
                .append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
            response
        }))
}

pub fn cors_layer(config: &Config) -> CorsLayer {
    let mut cors = CorsLayer::new()
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
        ])
        .allow_headers(Any);

    if config.cors_allow_any() {
        cors = cors.allow_origin(Any);
    } else {
        let origins = config
            .cors_allowed_origins
            .iter()
            .filter_map(|origin| match HeaderValue::from_str(origin) {
                Ok(value) => Some(value),
                Err(_) => {
                    tracing::warn!(origin, "Invalid CORS origin ignored");
                    None
                }
            })
            .collect::<Vec<_>>();

        cors = cors.allow_origin(AllowOrigin::list(origins));
    }

    cors
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use std::fs;
    use tower::ServiceExt;

    #[tokio::test]
    async fn guest_chunks_negotiate_the_encoding_and_fall_back_to_originals() {
        let dir = tempfile::tempdir().unwrap();
        let assets = dir.path().join("assets");
        fs::create_dir(&assets).unwrap();
        fs::write(assets.join("app.js"), "original").unwrap();
        fs::write(assets.join("app.js.gz"), "compressed").unwrap();
        fs::write(assets.join("plain.js"), "plain").unwrap();
        fs::write(dir.path().join("index.html"), "spa").unwrap();
        let router = Router::new()
            .nest(
                "/assets",
                guest_assets(dir.path().to_str().unwrap(), "assets"),
            )
            .fallback_service(ServeFile::new(dir.path().join("index.html")));
        for (file, accept, expected, zipped) in [
            ("app.js", "gzip", "compressed", true),
            ("app.js", "identity", "original", false),
            ("app.js", "gzip;q=0", "original", false),
            ("plain.js", "gzip", "plain", false),
        ] {
            let request = Request::get(format!("/assets/{file}"))
                .header(header::ACCEPT_ENCODING, accept)
                .body(Body::empty())
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::VARY], "Accept-Encoding");
            assert!(response.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .contains("javascript"));
            assert_eq!(
                response
                    .headers()
                    .get(header::CONTENT_ENCODING)
                    .map(|v| v.as_bytes()),
                zipped.then_some(b"gzip".as_slice())
            );
            assert_eq!(to_bytes(response.into_body(), 64).await.unwrap(), expected);
        }

        for (path, status) in [
            ("/assets/gone.js", StatusCode::NOT_FOUND),
            ("/space/1", StatusCode::OK),
        ] {
            let request = Request::get(path).body(Body::empty()).unwrap();
            assert_eq!(
                router.clone().oneshot(request).await.unwrap().status(),
                status
            );
        }
    }
}
