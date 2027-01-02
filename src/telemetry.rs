use tracing::{Level, Metadata};
use tracing_subscriber::{filter::filter_fn, prelude::*, EnvFilter};

use crate::config::Config;

// Transport-level debug/trace messages contain raw frames, including Registry
// bearer tokens and home invitations. An environment directive must never
// override this ceiling, even for an individual parser or transport module.
fn safe_transport_log(metadata: &Metadata<'_>) -> bool {
    let target = metadata.target();
    let transport = target.starts_with("socketioxide")
        || target.starts_with("engineioxide")
        || target.starts_with("tungstenite")
        || target.starts_with("tokio_tungstenite");
    !transport || *metadata.level() <= Level::WARN
}

pub fn init(config: &Config) {
    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(config.log_level.as_str()))
        .unwrap_or_else(|_| EnvFilter::new("info"));

    tracing_subscriber::registry()
        .with(filter)
        .with(filter_fn(safe_transport_log))
        .with(tracing_subscriber::fmt::layer())
        .init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_payloads_stay_disabled_when_tracing_is_enabled() {
        let subscriber = tracing_subscriber::registry()
            .with(EnvFilter::new("trace,socketioxide::client=trace"))
            .with(filter_fn(safe_transport_log));
        tracing::subscriber::with_default(subscriber, || {
            assert!(!tracing::enabled!(target: "socketioxide::client", Level::DEBUG));
            assert!(!tracing::enabled!(target: "socketioxide::parser", Level::TRACE));
            assert!(!tracing::enabled!(target: "engineioxide::socket", Level::DEBUG));
            assert!(!tracing::enabled!(target: "tungstenite::protocol", Level::TRACE));
            assert!(tracing::enabled!(target: "engineioxide::socket", Level::WARN));
            assert!(tracing::enabled!(target: "server::realtime", Level::DEBUG));
        });
    }
}
