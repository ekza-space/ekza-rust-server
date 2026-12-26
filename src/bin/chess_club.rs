//! Optional private LAN demo. Serve the exported --club index on the exact
//! loopback or LAN address supplied by the host. No public bind by default.
use axum::{
    extract::Request,
    http::{header, StatusCode},
    middleware::{self, Next},
    response::Response,
    Router,
};
use std::{
    error::Error,
    net::{Ipv4Addr, SocketAddrV4},
};
use tower_http::services::ServeFile;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let ip: Ipv4Addr = std::env::args()
        .nth(1)
        .as_deref()
        .unwrap_or("127.0.0.1")
        .parse()?;
    if !(ip.is_private() || ip.is_loopback()) {
        return Err("Use a private IPv4 address".into());
    }
    let addr = SocketAddrV4::new(ip, 3001);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let file = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "index.html".into());
    std::fs::metadata(&file)?;
    let host = addr.to_string();
    let origin = format!("http://{addr}");
    let app = Router::new()
        .route_service("/", ServeFile::new(file))
        .layer(server::realtime::chess_layer())
        .layer(middleware::from_fn(move |req: Request, next: Next| {
            let ok = req
                .headers()
                .get(header::HOST)
                .is_some_and(|v| v == host.as_str())
                && req
                    .headers()
                    .get(header::ORIGIN)
                    .is_none_or(|v| v == origin.as_str());
            async move {
                if !ok {
                    return Err(StatusCode::FORBIDDEN);
                }
                Ok::<Response, _>(next.run(req).await)
            }
        }));
    println!("EKZA Space · http://{addr}/");
    axum::serve(listener, app).await?;
    Ok(())
}
