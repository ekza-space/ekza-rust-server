//! Operator-managed bindings. A live room holds its original program and
//! storage binding. Only new allocations observe a changed catalog.
use super::{programs, storage::Binding};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{Arc, RwLock},
};

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Game {
    pub program: String,
    pub capacity: usize,
    pub nodes: BTreeMap<String, String>,
    #[serde(default)]
    pub drain: BTreeSet<String>,
    pub storage: Option<Binding>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub node: String,
    pub games: BTreeMap<String, Game>,
}
pub type Directory = Arc<RwLock<Arc<Catalog>>>;

pub fn id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 40
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
fn origin(url: &str) -> bool {
    if url == "local" {
        return true;
    }
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    (u.scheme() == "https"
        || u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "localhost")))
        && u.origin().ascii_serialization() == url
}
impl Catalog {
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let dir: Self = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if !id(&dir.node) {
            return Err("invalid node ID".to_owned());
        }
        for (key, g) in &dir.games {
            if !id(key)
                || !id(&g.program)
                || !(1..=4096).contains(&g.capacity)
                || g.nodes.is_empty()
                || g.nodes.iter().any(|(node, url)| {
                    !id(node) || !origin(url) || ((node == &dir.node) != (url == "local"))
                })
                || g.drain.iter().any(|node| !g.nodes.contains_key(node))
                || g.storage.as_ref().is_some_and(|b| !b.valid())
                || (g.nodes.contains_key(&dir.node) && programs::resolve(&g.program).is_none())
            {
                return Err(format!("invalid arena binding for {key}"));
            }
        }
        Ok(dir)
    }
}
pub fn watch(root: &Path) -> std::io::Result<Directory> {
    let mounted = std::env::var_os("ARENA_CONFIG");
    let file = mounted
        .as_ref()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| root.join("arena.json"));
    let mut last = match std::fs::read(&file) {
        Ok(b) => b,
        Err(e) if mounted.is_none() && e.kind() == std::io::ErrorKind::NotFound => {
            include_bytes!("default.json").to_vec()
        }
        Err(e) => return Err(e),
    };
    let current = Arc::new(RwLock::new(Arc::new(
        Catalog::parse(&last).map_err(std::io::Error::other)?,
    )));
    let handle = Arc::downgrade(&current);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let Some(dir) = handle.upgrade() else { break };
            let Ok(bytes) = tokio::fs::read(&file).await else {
                continue;
            };
            if bytes == last {
                continue;
            }
            last = bytes;
            match Catalog::parse(&last) {
                Ok(next) => {
                    let mut current = dir.write().unwrap();
                    if next.node != current.node {
                        tracing::error!("arena node name change requires restart");
                        continue;
                    }
                    tracing::info!(bindings = next.games.len(), "arena catalog updated");
                    *current = Arc::new(next);
                }
                Err(error) => tracing::error!(%error,"keeping last valid arena catalog"),
            }
        }
    });
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_declared_modules_and_safe_bindings_are_local() {
        let src = include_str!("default.json");
        assert!(Catalog::parse(src.as_bytes()).is_ok());
        for bad in [
            src.replace("nightshift-v1", "other"),
            src.replace("matches", "custom_sql"),
            src.replace("nightshift", "../db"),
            src.replace("local", "https://alternate.example"),
            src.replace(
                "\"main\": \"local\"",
                "\"west\": \"http://outside.example\"",
            ),
        ] {
            assert!(Catalog::parse(bad.as_bytes()).is_err());
        }
        let mut remote = serde_json::from_str::<serde_json::Value>(src).unwrap();
        remote["games"]["puzzle"] = serde_json::json!({"program":"puzzle-v2","nodes":{"west":"https://west.example"},"capacity":8});
        assert!(Catalog::parse(&serde_json::to_vec(&remote).unwrap()).is_ok());
    }
}
