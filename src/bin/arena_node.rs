//! Optional worker without room RPC, wallets, account sessions or static files.
#[path = "arena_node/admin.rs"]
mod admin;
use axum::{routing::get, Json, Router};
use server::{app::cors_layer, arena, config::Config, origin_guard::OriginGuardLayer, telemetry};
use socketioxide::SocketIo;
use std::sync::Arc;
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if !args.is_empty() {
        return admin::run(&args);
    }
    let config = Config::from_env()?;
    if config.guest_rooms.is_some() {
        return Err("Use a full arena worker environment".into());
    }
    telemetry::init(&config);
    let (layer, io) = SocketIo::builder().max_payload(4096).build_layer();
    let host = arena::mount(&io, &config.data_dir)?;
    let app = Router::new()
        .route("/health", get(move || async move { Json(host.status()) }))
        .layer(layer)
        .layer(cors_layer(&config))
        .layer(OriginGuardLayer::new(Arc::new(config.clone())));
    let listener = tokio::net::TcpListener::bind(config.bind_addr()).await?;
    tracing::info!(addr=%listener.local_addr()?, "arena server listening");
    axum::serve(listener, app).await?;
    Ok(())
}
