use axum::routing::post;
use axum::Router;

use crate::state::AppState;

mod echo;

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/room-assets/{room}/{hash}",
            axum::routing::get(crate::realtime::assets::download),
        )
        .route("/echo", post(echo::handler))
}
