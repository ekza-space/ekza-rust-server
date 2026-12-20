use axum::extract::Request;
use axum::http::{header, HeaderValue, Method};
use axum::middleware::{from_fn, map_response, Next};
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
    let router = routes::router(state).layer(TraceLayer::new_for_http());
    let files = ServeDir::new(&config.static_dir)
        .fallback(ServeFile::new(format!("{}/index.html", config.static_dir)));
    if config.guest_rooms.is_none() {
        return router.fallback_service(files);
    }
    let mut guest = Router::new().fallback_service(files);
    for path in ["assets", "avatars/defaults"] {
        guest = guest.nest(&format!("/{path}"), guest_assets(&config.static_dir, path));
    }
    router.fallback_service(guest.layer(from_fn(guest_cache)))
}

// Vite emits an eight-character base64url hash immediately before the
// extension. Plain files such as the avatar GLBs can change at a stable URL.
fn versioned_asset(path: &str) -> bool {
    let Some((stem, ext)) = path
        .strip_prefix("/assets/")
        .and_then(|file| file.rsplit_once('.'))
    else {
        return false;
    };
    let bytes = stem.as_bytes();
    matches!(ext, "js" | "css" | "wasm" | "ttf")
        && !stem.contains('/')
        && bytes.len() > 9
        && bytes[bytes.len() - 9] == b'-'
        && bytes[bytes.len() - 8..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

async fn guest_cache(mut request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let immutable = versioned_asset(path);
    let navigation = !["/assets/", "/avatars/defaults/", "/textures/"]
        .iter()
        .any(|prefix| path.starts_with(prefix));
    if navigation {
        // An older cached HTML document may still carry these validators.
        // Archives can have identical or *older* mtimes after a rollback.
        request.headers_mut().remove(header::IF_MODIFIED_SINCE);
        request.headers_mut().remove(header::IF_NONE_MATCH);
    }
    let mut response = next.run(request).await;
    let status = response.status();
    let value =
        if navigation || !(status.is_success() || status == axum::http::StatusCode::NOT_MODIFIED) {
            "no-store"
        } else if immutable {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(value));
    response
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
    async fn guest_navigation_ignores_old_dates_and_only_hashed_successes_are_immutable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("assets")).unwrap();
        fs::write(root.join("assets/scene-8MRs-3_c.js"), "module").unwrap();
        fs::write(root.join("assets/app.js"), "plain").unwrap();
        fs::write(root.join("index.html"), "current").unwrap();
        let router = Router::new()
            .nest("/assets", guest_assets(root.to_str().unwrap(), "assets"))
            .fallback_service(ServeDir::new(root).fallback(ServeFile::new(root.join("index.html"))))
            .layer(from_fn(guest_cache));
        for path in ["/", "/index.html", "/s/1", "/space/2"] {
            let request = Request::get(path)
                .header(header::IF_MODIFIED_SINCE, "Tue, 01 Jan 2030 00:00:00 GMT")
                .body(Body::empty())
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(to_bytes(response.into_body(), 64).await.unwrap(), "current");
        }
        for (path, policy) in [
            (
                "/assets/scene-8MRs-3_c.js",
                "public, max-age=31536000, immutable",
            ),
            ("/assets/app.js", "no-cache"),
            ("/assets/removed-8MRs-3_c.js", "no-store"),
        ] {
            let request = Request::get(path).body(Body::empty()).unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.headers()[header::CACHE_CONTROL], policy, "{path}");
        }
        assert!(!versioned_asset("/avatars/defaults/witch-12345678.glb"));
        assert!(!versioned_asset("/assets/app-1234567.js"));
    }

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
